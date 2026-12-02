use super::*;

/// Strictly lock-free, zero-subprocess snapshot of local `agy` accounts for
/// `delegate snapshot --json`, `delegate agy account list/status`, and `delegate-tui`.
/// Never reads or exposes secret tokens.
pub fn snapshot_json() -> Value {
    snapshot_json_opts(RunningAgyScanMode::FullProc, None)
}

// ---------------------------------------------------------------------------
// Real Quota via `agy -p /usage </dev/null` + Cache in State Dir
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct QuotaPoolEntry {
    pub pool: String,
    pub window: String,       // "weekly" | "fiveHour" | "other"
    pub window_label: String, // e.g. "Weekly Limit Remaining"
    pub remaining_pct: f64,
    pub reset_at: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ParsedAgyUsage {
    pub entries: Vec<QuotaPoolEntry>,
    pub unknown_lines: Vec<String>,
}

pub(super) fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for ch in chars.by_ref() {
                        if ('@'..='~').contains(&ch) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(ch) = chars.next() {
                        if ch == '\x07' {
                            break;
                        }
                        if ch == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }
        if c != '\r' {
            out.push(c);
        }
    }
    out
}

fn classify_usage_window(label: &str) -> &'static str {
    let low = label.to_ascii_lowercase();
    if low.contains("weekly") || low.contains("week") || low.contains("7d") || low.contains("7 day") {
        "weekly"
    } else if low.contains("five hour")
        || low.contains("5 hour")
        || low.contains("5h")
        || low.contains("five-hour")
        || low.contains("5-hour")
    {
        "fiveHour"
    } else {
        "other"
    }
}

fn parse_pct_value(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let num = trimmed.strip_suffix('%').unwrap_or(trimmed).trim();
    let v = num.parse::<f64>().ok()?;
    if !v.is_finite() || !(0.0..=100.0).contains(&v) {
        return None;
    }
    Some((v * 100.0).round() / 100.0)
}

/// Parse stdout of `agy -p /usage </dev/null`.
///
/// Expected TSV format:
///   `Gemini Models\tWeekly Limit Remaining\t97%\t2026-11-30T20:09:03Z`
///   `Claude and GPT models\tFive Hour Limit Remaining\t92%\t2026-11-24T07:32:40Z`
///
/// Missing columns (e.g. absent reset timestamp) or missing windows are tolerated,
/// and any unrecognized/non-TSV lines are preserved verbatim in `unknown_lines` without error.
pub fn parse_agy_usage_output(raw: &str) -> ParsedAgyUsage {
    let mut parsed = ParsedAgyUsage::default();
    for raw_line in raw.lines() {
        let clean = strip_ansi(raw_line);
        let trimmed = clean.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cols: Vec<&str> = clean.split('\t').map(str::trim).collect();
        if cols.len() >= 3 && !cols[0].is_empty() && !cols[1].is_empty() {
            if let Some(pct) = parse_pct_value(cols[2]) {
                let window = classify_usage_window(cols[1]).to_string();
                let reset_at = cols.get(3).copied().unwrap_or("").to_string();
                parsed.entries.push(QuotaPoolEntry {
                    pool: cols[0].to_string(),
                    window,
                    window_label: cols[1].to_string(),
                    remaining_pct: pct,
                    reset_at,
                });
                continue;
            }
        }
        parsed.unknown_lines.push(trimmed.to_string());
    }
    parsed
}

pub fn quota_cache_path_in(state_root: &Path) -> PathBuf {
    state_root.join("agy-quota.json")
}

/// Lock-free read of `<state>/agy-quota.json`.
pub fn load_quota_cache() -> Value {
    load_quota_cache_in(&state_dir())
}

pub fn load_quota_cache_in(state_root: &Path) -> Value {
    let v = json(quota_cache_path_in(state_root));
    if v.is_object() && v["accounts"].is_object() {
        v
    } else {
        json!({
            "schemaVersion": QUOTA_CACHE_SCHEMA_VERSION,
            "updatedAt": "",
            "updatedEpoch": 0,
            "accounts": {}
        })
    }
}

pub(super) fn save_quota_cache_in(state_root: &Path, doc: &Value) -> Res<()> {
    let path = quota_cache_path_in(state_root);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    write_json(&path, doc)
}

pub fn format_age_compact(age_secs: i64) -> String {
    let s = age_secs.max(0);
    if s < 60 {
        format!("{s}s前")
    } else if s < 3600 {
        format!("{}m前", s / 60)
    } else if s < 86400 {
        let h = s / 3600;
        let m = (s % 3600) / 60;
        if m == 0 {
            format!("{h}h前")
        } else {
            format!("{h}h{m:02}m前")
        }
    } else {
        let d = s / 86400;
        let h = (s % 86400) / 3600;
        if h == 0 {
            format!("{d}d前")
        } else {
            format!("{d}d{h}h前")
        }
    }
}

pub fn format_countdown_compact(rem_secs: i64) -> String {
    if rem_secs <= 0 {
        return "已重置".to_string();
    }
    if rem_secs < 60 {
        format!("{rem_secs}s")
    } else if rem_secs < 3600 {
        format!("{}m", rem_secs / 60)
    } else if rem_secs < 48 * 3600 {
        let h = rem_secs / 3600;
        let m = (rem_secs % 3600) / 60;
        if m == 0 {
            format!("{h}h")
        } else {
            format!("{h}h{m:02}m")
        }
    } else {
        let d = rem_secs / 86400;
        let h = (rem_secs % 86400) / 3600;
        if h == 0 {
            format!("{d}d")
        } else {
            format!("{d}d{h}h")
        }
    }
}

/// Sanitize an auth/quota error string before storing in `agy-quota.json` / `colab-status.json`
/// or surfacing in snapshots/CLI/TUI/hooks so OAuth tokens and email addresses never leak.
pub fn sanitize_error_for_storage(raw: &str) -> String {
    fn is_secret_key(k: &str) -> bool {
        let lower = k.trim_matches(|c: char| matches!(c, '"' | '\'' | '{' | '[' | '(' | ' '));
        let lower = lower.to_ascii_lowercase();
        matches!(
            lower.as_str(),
            "access_token"
                | "refresh_token"
                | "id_token"
                | "token"
                | "client_secret"
                | "api_key"
                | "apikey"
                | "authorization"
                | "x-api-key"
        )
    }

    fn is_secret_value(v: &str) -> bool {
        let core = v.trim_matches(|c: char| {
            matches!(
                c,
                '"' | '\'' | ',' | ';' | ')' | ']' | '}' | '(' | '[' | '{' | '<' | '>' | '.'
            )
        });
        core.starts_with("ya29.")
            || core.starts_with("1//")
            || core.starts_with("eyJ")
            || core.starts_with("AIza")
            || core.starts_with("GOCSPX-")
            || core.starts_with("sk-")
            || core.starts_with("ghp_")
            || core.starts_with("gho_")
    }

    fn sanitize_single_value(val: &str) -> String {
        let lead_len = val
            .find(|c: char| !matches!(c, '"' | '\'' | '(' | '[' | '{' | '<'))
            .unwrap_or(val.len());
        let tail_start = val
            .rfind(|c: char| !matches!(c, '"' | '\'' | ',' | ';' | ')' | ']' | '}' | '>' | '.'))
            .map(|i| i + val[i..].chars().next().map_or(0, char::len_utf8))
            .unwrap_or(lead_len);
        if tail_start <= lead_len {
            return val.to_string();
        }
        let prefix = &val[..lead_len];
        let core = &val[lead_len..tail_start];
        let suffix = &val[tail_start..];
        if is_secret_value(core) {
            return format!("{prefix}[redacted]{suffix}");
        }
        if is_valid_email_token(core) {
            return format!("{prefix}[redacted-email]{suffix}");
        }
        val.to_string()
    }

    let mut out_words: Vec<String> = Vec::new();
    let mut redact_next_secret = false;
    for raw_word in raw.split_whitespace() {
        if redact_next_secret {
            redact_next_secret = false;
            let suffix = raw_word
                .rfind(|c: char| !matches!(c, '"' | '\'' | ',' | ';' | ')' | ']' | '}'))
                .map(|i| &raw_word[i + raw_word[i..].chars().next().map_or(0, char::len_utf8)..])
                .unwrap_or("");
            out_words.push(format!("[redacted]{suffix}"));
            continue;
        }
        let lower = raw_word.to_ascii_lowercase();
        if lower == "bearer" || lower == "bearer:" {
            redact_next_secret = true;
            out_words.push(raw_word.to_string());
            continue;
        }
        if let Some(sep_idx) = raw_word.find(['=', ':']) {
            let key = &raw_word[..sep_idx];
            let sep = &raw_word[sep_idx..=sep_idx];
            let val = &raw_word[sep_idx + 1..];
            if is_secret_key(key) {
                if val.is_empty() || val.trim_matches(|c: char| matches!(c, '"' | '\'')).is_empty()
                {
                    redact_next_secret = true;
                    out_words.push(format!("{key}{sep}"));
                } else {
                    let suffix = val
                        .rfind(|c: char| !matches!(c, '"' | '\'' | ',' | ';' | ')' | ']' | '}'))
                        .map(|i| &val[i + val[i..].chars().next().map_or(0, char::len_utf8)..])
                        .unwrap_or("");
                    out_words.push(format!("{key}{sep}[redacted]{suffix}"));
                }
                continue;
            }
            if !val.is_empty() {
                let sanitized_val = sanitize_single_value(val);
                if sanitized_val != val {
                    out_words.push(format!("{key}{sep}{sanitized_val}"));
                    continue;
                }
            }
        }
        out_words.push(sanitize_single_value(raw_word));
    }
    clip(&out_words.join(" "), 240)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgyAuthFailure {
    pub id: String,
    pub auth_failed_epoch: i64,
    pub auth_failed_at: Option<String>,
    pub last_error: Option<String>,
}

/// Strictly read-only, zero-lock, zero-subprocess scan of `<state>/agy-quota.json`
/// for any configured agy slot (active or backup) currently in `authFailed` state.
pub fn detect_auth_failures_in(state_root: &Path) -> Vec<AgyAuthFailure> {
    let qpath = state_root.join("agy-quota.json");
    if !qpath.is_file() {
        return Vec::new();
    }
    let cache = json(&qpath);
    let Some(accts) = cache["accounts"].as_object() else {
        return Vec::new();
    };
    let root = accounts_root();
    let use_real_accounts = state_root == state_dir() && accounts_meta_path(&root).is_file();
    let real_state = if use_real_accounts {
        Some(load_state(&root))
    } else {
        None
    };

    let mut out: Vec<AgyAuthFailure> = Vec::new();
    let mut keys: Vec<&String> = accts.keys().collect();
    keys.sort();
    for id in keys {
        if let Some(ref st) = real_state {
            if st["accounts"].get(id).is_none() {
                continue;
            }
        }
        let acct = &accts[id];
        let auth_ep = acct["authFailedEpoch"].as_i64().unwrap_or(0);
        if auth_ep <= 0 {
            continue;
        }
        let fetched_ep = acct["fetchedEpoch"].as_i64().unwrap_or(0);
        if b(acct, "ok") && fetched_ep > auth_ep {
            continue;
        }
        if use_real_accounts && !slot_is_auth_failed(&slot_dir(&root, id), acct) {
            continue;
        }
        let auth_failed_at = acct["authFailedAt"]
            .as_str()
            .filter(|v| !v.is_empty())
            .map(str::to_string);
        let last_error = acct["lastError"]
            .as_str()
            .or_else(|| acct["error"].as_str())
            .filter(|v| !v.trim().is_empty())
            .map(sanitize_error_for_storage)
            .filter(|v| !v.is_empty());
        out.push(AgyAuthFailure {
            id: id.clone(),
            auth_failed_epoch: auth_ep,
            auth_failed_at,
            last_error,
        });
    }
    out
}

/// Enrich a cached per-account quota record with live `ageSeconds` and per-entry `resetInSeconds`.
pub fn enrich_quota_for_snapshot(raw_acct: &Value, now_ep: i64) -> Option<Value> {
    if !raw_acct.is_object() {
        return None;
    }
    let fetched_at = s(raw_acct, "fetchedAt");
    let fetched_ep = raw_acct["fetchedEpoch"]
        .as_i64()
        .or_else(|| iso_epoch(fetched_at))
        .unwrap_or(0);
    let raw_auth_failed_ep = raw_acct["authFailedEpoch"].as_i64().unwrap_or(0);
    let auth_failed_at = s(raw_acct, "authFailedAt");
    let active_auth_failed =
        raw_auth_failed_ep > 0 && !(b(raw_acct, "ok") && fetched_ep > raw_auth_failed_ep);
    if fetched_at.is_empty() && fetched_ep == 0 && !active_auth_failed {
        return None;
    }
    let age_seconds = if fetched_ep > 0 {
        (now_ep - fetched_ep).max(0)
    } else if active_auth_failed {
        (now_ep - raw_auth_failed_ep).max(0)
    } else {
        0
    };
    let entries: Vec<Value> = raw_acct["entries"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|e| {
            let mut obj = e.clone();
            let reset_at = s(e, "resetAt");
            if let Some(rep) = iso_epoch(reset_at) {
                obj["resetInSeconds"] = json!((rep - now_ep).max(0));
            }
            obj
        })
        .collect();
    let unknown_lines: Vec<Value> = raw_acct["unknownLines"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut out = json!({
        "fetchedAt": fetched_at,
        "fetchedEpoch": fetched_ep,
        "ageSeconds": age_seconds,
        "ok": b(raw_acct, "ok"),
        "entries": entries,
        "unknownLines": unknown_lines,
    });
    if b(raw_acct, "identityMismatch") {
        out["identityMismatch"] = json!(true);
    }
    if let Some(exp) = raw_acct["expectedEmail"].as_str().filter(|e| !e.is_empty()) {
        out["expectedEmail"] = json!(exp);
    }
    if let Some(obs) = raw_acct["observedEmail"].as_str().filter(|e| !e.is_empty()) {
        out["observedEmail"] = json!(obs);
    }
    if let Some(at) = raw_acct["mismatchAt"].as_str().filter(|e| !e.is_empty()) {
        out["mismatchAt"] = json!(at);
    }
    if active_auth_failed {
        out["authFailedEpoch"] = json!(raw_auth_failed_ep);
        if !auth_failed_at.is_empty() {
            out["authFailedAt"] = json!(auth_failed_at);
        }
    }
    if let Some(err) = raw_acct["lastError"].as_str().filter(|e| !e.is_empty()) {
        let clean = sanitize_error_for_storage(err);
        if !clean.is_empty() {
            out["lastError"] = json!(clean);
        }
    }
    if let Some(err) = raw_acct["error"].as_str().filter(|e| !e.is_empty()) {
        let clean = sanitize_error_for_storage(err);
        if !clean.is_empty() {
            out["error"] = json!(clean);
        }
    }
    Some(out)
}

fn quota_timeout_secs() -> u64 {
    env::var("DELEGATE_AGY_QUOTA_TIMEOUT")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(DEFAULT_QUOTA_TIMEOUT_SECS)
}

pub(super) fn models_timeout_secs() -> u64 {
    env::var("DELEGATE_AGY_MODELS_TIMEOUT")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or_else(quota_timeout_secs)
}

pub(super) fn preserve_real_toolchain_envs(cmd: &mut Command, real_home: &Path) {
    for (key, rel) in [("RUSTUP_HOME", ".rustup"), ("CARGO_HOME", ".cargo")] {
        if env::var_os(key).is_none_or(|v| v.is_empty()) {
            cmd.env(key, real_home.join(rel));
        }
    }
}

fn run_agy_isolated_cmd(
    agy_bin: &Path,
    args: &[&str],
    cmd_label: &str,
    target_home: &Path,
    real_home: &Path,
    isolated_temp_home: bool,
    timeout_secs: u64,
) -> Result<(String, String), String> {
    let mut cmd = Command::new(agy_bin);
    crate::common::strip_antigravity_env(&mut cmd);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("AGY_SWAP_SKIP_SYNC", "1");
    if isolated_temp_home {
        cmd.env("HOME", target_home)
            .env("XDG_CONFIG_HOME", target_home.join(".config"))
            .env("XDG_CACHE_HOME", target_home.join(".cache"))
            .env("XDG_STATE_HOME", target_home.join(".local/state"));
        preserve_real_toolchain_envs(&mut cmd, real_home);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to run {} ({cmd_label}): {e}", agy_bin.display()))?;

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let out_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut p) = stdout_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });
    let err_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut p) = stderr_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Ok(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(format!("{cmd_label} timed out after {timeout_secs}s"));
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(e) => break Err(format!("wait {cmd_label} failed: {e}")),
        }
    };

    let stdout_bytes = out_handle.join().unwrap_or_default();
    let stderr_bytes = err_handle.join().unwrap_or_default();
    let st = status?;
    let stdout = String::from_utf8_lossy(&stdout_bytes).into_owned();
    let stderr = String::from_utf8_lossy(&stderr_bytes).into_owned();
    if !st.success() {
        let msg = if !stderr.trim().is_empty() {
            clip(stderr.trim(), 240)
        } else if !stdout.trim().is_empty() {
            clip(stdout.trim(), 240)
        } else {
            format!("exit status {st}")
        };
        return Err(format!("{cmd_label} failed: {msg}"));
    }
    Ok((stdout, stderr))
}

fn run_agy_usage_cmd(
    agy_bin: &Path,
    target_home: &Path,
    real_home: &Path,
    isolated_temp_home: bool,
    timeout_secs: u64,
) -> Result<(String, String), String> {
    run_agy_isolated_cmd(
        agy_bin,
        &["-p", "/usage"],
        "agy -p /usage",
        target_home,
        real_home,
        isolated_temp_home,
        timeout_secs,
    )
}

pub(super) fn run_agy_models_cmd(
    agy_bin: &Path,
    target_home: &Path,
    real_home: &Path,
    isolated_temp_home: bool,
    timeout_secs: u64,
) -> Result<(String, String), String> {
    run_agy_isolated_cmd(
        agy_bin,
        &["models"],
        "agy models",
        target_home,
        real_home,
        isolated_temp_home,
        timeout_secs,
    )
}

pub(super) const IDENTITY_MISMATCH_MSG: &str = "身份不符，未更新";

fn is_valid_email_token(cand: &str) -> bool {
    let Some((local, domain)) = cand.split_once('@') else {
        return false;
    };
    if local.is_empty()
        || domain.is_empty()
        || domain.contains('@')
        || local.starts_with('.')
        || local.ends_with('.')
        || !local
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'%' | b'+' | b'-'))
    {
        return false;
    }
    let labels: Vec<&str> = domain.split('.').collect();
    if labels.len() < 2 {
        return false;
    }
    for label in &labels {
        if label.is_empty()
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return false;
        }
    }
    let tld = labels[labels.len() - 1];
    tld.len() >= 2 && tld.bytes().all(|b| b.is_ascii_alphabetic())
}

pub(super) fn push_unique_email_ci(dst: &mut Vec<String>, email: &str) {
    let trimmed = email.trim();
    if trimmed.is_empty() {
        return;
    }
    if !dst.iter().any(|e| e.eq_ignore_ascii_case(trimmed)) {
        dst.push(trimmed.to_string());
    }
}

fn extract_email_tokens(line: &str) -> Vec<String> {
    let clean = strip_ansi(line);
    let mut found = Vec::new();
    for raw_tok in clean.split_whitespace() {
        if raw_tok.contains("://") || raw_tok.contains('/') {
            continue;
        }
        let stripped = raw_tok.trim_matches(|c: char| {
            matches!(
                c,
                '"' | '\'' | ',' | ';' | '(' | ')' | '<' | '>' | '[' | ']' | '{' | '}' | '.'
            )
        });
        let candidate = stripped
            .rsplit_once('=')
            .or_else(|| stripped.rsplit_once(':'))
            .map(|(_, rhs)| rhs)
            .unwrap_or(stripped)
            .trim_matches(|c: char| {
                matches!(
                    c,
                    '"' | '\'' | ',' | ';' | '(' | ')' | '<' | '>' | '[' | ']' | '{' | '}' | '.'
                )
            });
        if is_valid_email_token(candidate) {
            push_unique_email_ci(&mut found, candidate);
        }
    }
    found
}

/// Extract any identity emails present in `agy -p /usage` stdout/stderr (skipping standard TSV quota rows).
pub(super) fn extract_identity_emails_from_output(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    for line in text.lines() {
        let clean = strip_ansi(line);
        let cols: Vec<&str> = clean.split('\t').map(str::trim).collect();
        if cols.len() >= 3 && !cols[0].is_empty() && !cols[1].is_empty() && parse_pct_value(cols[2]).is_some() {
            continue;
        }
        for email in extract_email_tokens(&clean) {
            push_unique_email_ci(&mut found, &email);
        }
    }
    found
}

/// Extract OAuth authenticated emails written by `agy` to its isolated `TempHome` log directory.
pub(super) fn extract_identity_emails_from_agy_logs(temp_home: &Path) -> Vec<String> {
    let log_dir = temp_home.join(".gemini/antigravity-cli/log");
    let Ok(entries) = fs::read_dir(&log_dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("log"))
        .collect();
    paths.sort();
    let mut found = Vec::new();
    for p in paths {
        let Ok(raw) = fs::read_to_string(&p) else {
            continue;
        };
        for line in raw.lines() {
            let low = line.to_ascii_lowercase();
            if low.contains("applyauthresult")
                || low.contains("authenticated successfully as")
                || low.contains("oauth: authenticated")
            {
                for email in extract_email_tokens(line) {
                    push_unique_email_ci(&mut found, &email);
                }
            }
        }
    }
    found
}

/// Verify that the identity actually used during `/usage` matches `expected_email`.
/// Returns `Ok(())` when verified, or `Err(observed_email)` (empty string if no identity could be observed).
pub(super) fn verify_slot_identity(
    expected_email: &str,
    cred_emails: &[(&str, String)],
    output_emails: &[String],
    log_emails: &[String],
) -> Result<(), String> {
    let expected = expected_email.trim();
    let mut observed: Vec<String> = Vec::new();
    for e in log_emails {
        push_unique_email_ci(&mut observed, e);
    }
    for e in output_emails {
        push_unique_email_ci(&mut observed, e);
    }
    for (_, e) in cred_emails {
        push_unique_email_ci(&mut observed, e);
    }

    if expected.is_empty() {
        if observed.len() > 1 {
            return Err(observed[1].clone());
        }
        return Ok(());
    }

    if observed.is_empty() {
        return Err(String::new());
    }
    for actual in &observed {
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(actual.clone());
        }
    }
    Ok(())
}

#[derive(Debug)]
pub(super) struct SlotQuotaFetch {
    pub(super) id: String,
    pub(super) ok: bool,
    pub(super) identity_mismatch: bool,
    pub(super) expected_email: String,
    pub(super) observed_email: String,
    pub(super) error: Option<String>,
    pub(super) parsed: ParsedAgyUsage,
    pub(super) refreshed_creds: usize,
}

impl SlotQuotaFetch {
    pub(super) fn error_result(id: &str, expected_email: &str, err: String) -> Self {
        Self {
            id: id.to_string(),
            ok: false,
            identity_mismatch: false,
            expected_email: expected_email.to_string(),
            observed_email: String::new(),
            error: Some(err),
            parsed: ParsedAgyUsage::default(),
            refreshed_creds: 0,
        }
    }

    pub(super) fn mismatch_result(id: &str, expected_email: &str, observed_email: String) -> Self {
        Self {
            id: id.to_string(),
            ok: false,
            identity_mismatch: true,
            expected_email: expected_email.to_string(),
            observed_email,
            error: Some(IDENTITY_MISMATCH_MSG.to_string()),
            parsed: ParsedAgyUsage::default(),
            refreshed_creds: 0,
        }
    }
}

pub(super) fn seed_keyring_markers(real_home: &Path, temp_home: &Path) {
    for marker in KEYRING_MARKERS {
        let src = real_home.join(marker);
        if src.is_file() {
            let dst = temp_home.join(marker);
            if let Some(parent) = dst.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = fs::copy(&src, &dst);
        }
    }
}

/// Run `agy -p /usage </dev/null` for a single account slot in an isolated `0700` temp HOME.
///
/// Every slot — including the active slot — runs from its own stored slot credentials in a
/// fresh `TempHome`, never in real `HOME`, so long-lived interactive `agy` processes refreshing
/// another account's token into `~/.gemini/antigravity-cli/antigravity-oauth-token` can never
/// cross-contaminate quota results.
///
/// Before accepting quota or writing back refreshed credentials (`0600`, under `.lock`),
/// verifies that the actual identity (slot credential emails + `agy` output + isolated `agy` log)
/// equals the target slot's expected email.
fn fetch_quota_for_slot(
    agy_bin: &Path,
    real_home: &Path,
    root: &Path,
    id: &str,
    expected_email_in: &str,
    timeout_secs: u64,
) -> SlotQuotaFetch {
    let sdir = slot_dir(root, id);
    let expected_email = {
        let trimmed = expected_email_in.trim();
        if !trimmed.is_empty() {
            trimmed.to_string()
        } else {
            slot_email(&sdir).unwrap_or_default()
        }
    };
    if !slot_has_core_token(&sdir) {
        return SlotQuotaFetch::error_result(
            id,
            &expected_email,
            "slot missing core OAuth credentials".to_string(),
        );
    }
    let start_login_gen = slot_login_gen(&load_state(root), id);

    let temp_home = match TempHome::create() {
        Ok(t) => t,
        Err(err) => return SlotQuotaFetch::error_result(id, &expected_email, err),
    };
    seed_keyring_markers(real_home, &temp_home.path);
    if let Err(err) = install_slot_to_home(&sdir, &temp_home.path) {
        return SlotQuotaFetch::error_result(id, &expected_email, err);
    }

    // Pre-run identity guard: if any email-bearing credential in the slot disagrees with
    // `expected_email`, refuse before invoking `agy`.
    let pre_cred_emails = collect_home_cred_emails(&temp_home.path);
    if !expected_email.is_empty() {
        for (_, actual) in &pre_cred_emails {
            if !actual.eq_ignore_ascii_case(&expected_email) {
                return SlotQuotaFetch::mismatch_result(id, &expected_email, actual.clone());
            }
        }
    }

    // Snapshot credential bytes before running `agy -p /usage` to detect token refreshes.
    let mut before: BTreeMap<&'static str, Option<Vec<u8>>> = BTreeMap::new();
    for cf in CRED_FILES {
        let p = temp_home.path.join(cf.home_rel);
        let bytes = fs::read(&p).ok();
        before.insert(cf.slot_name, bytes);
    }

    let run_res = run_agy_usage_cmd(agy_bin, &temp_home.path, real_home, true, timeout_secs);

    let (stdout, stderr) = match run_res {
        Ok(pair) => pair,
        Err(err) => {
            drop(temp_home);
            return SlotQuotaFetch::error_result(id, &expected_email, err);
        }
    };

    // Post-run identity guard: verify credential files, agy stdout/stderr, and isolated agy logs
    // all match `expected_email` before persisting quota or writing back refreshed credentials.
    let post_cred_emails = collect_home_cred_emails(&temp_home.path);
    let mut output_emails = extract_identity_emails_from_output(&stdout);
    for e in extract_identity_emails_from_output(&stderr) {
        push_unique_email_ci(&mut output_emails, &e);
    }
    let log_emails = extract_identity_emails_from_agy_logs(&temp_home.path);
    if let Err(observed) =
        verify_slot_identity(&expected_email, &post_cred_emails, &output_emails, &log_emails)
    {
        drop(temp_home);
        return SlotQuotaFetch::mismatch_result(id, &expected_email, observed);
    }

    // Check if any credential files under temp HOME (e.g. ~/.gemini/*) were refreshed.
    let mut refreshed: Vec<(&CredFile, Vec<u8>)> = Vec::new();
    for cf in CRED_FILES {
        let p = temp_home.path.join(cf.home_rel);
        if let Ok(after_bytes) = fs::read(&p) {
            if !after_bytes.is_empty()
                && before.get(cf.slot_name).and_then(Option::as_ref) != Some(&after_bytes)
                && cred_file_valid_for_email(cf, &after_bytes, &expected_email)
            {
                refreshed.push((cf, after_bytes));
            }
        }
    }

    let mut refreshed_creds = 0usize;
    if !refreshed.is_empty() {
        if let Ok(_lock) = acquire_accounts_lock(root) {
            let mut st = load_state(root);
            if st["accounts"].get(id).is_some() && slot_login_gen(&st, id) == start_login_gen {
                let _ = ensure_dir_mode(&sdir, 0o700);
                for (cf, bytes) in &refreshed {
                    let dst = sdir.join(cf.slot_name);
                    if let Some(merged) =
                        prepare_slot_file_writeback(cf, &dst, bytes, &expected_email)
                    {
                        if write_secret_0600(&dst, &merged, true).is_ok() {
                            refreshed_creds += 1;
                        }
                    }
                }
                if refreshed_creds > 0 {
                    if let Some(obj) = st["accounts"][id].as_object_mut() {
                        obj.insert("lastSyncedAt".into(), json!(iso()));
                    }
                    let _ = save_state(root, &st);
                }
            }
        }
    }

    drop(temp_home);

    SlotQuotaFetch {
        id: id.to_string(),
        ok: true,
        identity_mismatch: false,
        expected_email,
        observed_email: String::new(),
        error: None,
        parsed: parse_agy_usage_output(&stdout),
        refreshed_creds,
    }
}

pub(super) fn build_quota_history_point(now_ep: i64, entries: &[QuotaPoolEntry]) -> Option<Value> {
    if entries.is_empty() {
        return None;
    }
    let mut min_weekly: Option<f64> = None;
    let mut min_five_hour: Option<f64> = None;
    let mut pools: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    for e in entries {
        let reset_ep = (!e.reset_at.is_empty()).then(|| iso_epoch(&e.reset_at)).flatten();
        match e.window.as_str() {
            "weekly" => {
                min_weekly = Some(min_weekly.map_or(e.remaining_pct, |p| p.min(e.remaining_pct)));
                let entry = pools.entry(e.pool.clone()).or_default();
                entry.insert("weekly".into(), json!(e.remaining_pct));
                if let Some(rep) = reset_ep {
                    entry.insert("weeklyResetEp".into(), json!(rep));
                }
            }
            "fiveHour" => {
                min_five_hour =
                    Some(min_five_hour.map_or(e.remaining_pct, |p| p.min(e.remaining_pct)));
                let entry = pools.entry(e.pool.clone()).or_default();
                entry.insert("fiveHour".into(), json!(e.remaining_pct));
                if let Some(rep) = reset_ep {
                    entry.insert("fiveHourResetEp".into(), json!(rep));
                }
            }
            _ => {}
        }
    }
    if min_weekly.is_none() && min_five_hour.is_none() {
        return None;
    }
    let mut pt = Map::new();
    pt.insert("epoch".into(), json!(now_ep));
    if let Some(w) = min_weekly {
        pt.insert("weekly".into(), json!(w));
    }
    if let Some(fh) = min_five_hour {
        pt.insert("fiveHour".into(), json!(fh));
    }
    if !pools.is_empty() {
        let pools_val: Map<String, Value> = pools
            .into_iter()
            .map(|(k, v)| (k, Value::Object(v)))
            .collect();
        pt.insert("pools".into(), Value::Object(pools_val));
    }
    Some(Value::Object(pt))
}

#[derive(Debug, Clone)]
pub struct QuotaRefreshOptions {
    pub force: bool,
    pub min_interval_secs: i64,
    pub failure_backoff_secs: i64,
    pub lock_wait_timeout: Duration,
    pub slot_filter: Option<Vec<String>>,
    /// When true, also refresh a healthy slot whose local access token is still valid but will
    /// expire within `TOKEN_EXPIRY_KEEPALIVE_LEAD_SECS` (and hasn't been refreshed in the last
    /// `DEFAULT_MIN_REFRESH_SECS`).
    pub check_token_expiry_lead: bool,
}

impl QuotaRefreshOptions {
    pub fn forced() -> Self {
        Self {
            force: true,
            min_interval_secs: 0,
            failure_backoff_secs: 0,
            lock_wait_timeout: Duration::from_secs(30),
            slot_filter: None,
            check_token_expiry_lead: false,
        }
    }

    pub fn auto_stale(min_interval_secs: i64, slot_filter: Option<Vec<String>>) -> Self {
        Self {
            force: false,
            min_interval_secs: min_interval_secs.max(60),
            failure_backoff_secs: REFRESH_FAILURE_BACKOFF_SECS,
            lock_wait_timeout: Duration::from_secs(15),
            slot_filter,
            check_token_expiry_lead: false,
        }
    }

    /// Conservative periodic keepalive for idle healthy backup slots (default 6h or before
    /// imminent token expiry), non-blocking `LOCK_NB` so concurrent launches never stall.
    pub fn backup_keepalive(
        keepalive_interval_secs: i64,
        slot_filter: Option<Vec<String>>,
    ) -> Self {
        Self {
            force: false,
            min_interval_secs: keepalive_interval_secs.max(DEFAULT_MIN_REFRESH_SECS),
            failure_backoff_secs: REFRESH_FAILURE_BACKOFF_SECS,
            lock_wait_timeout: Duration::ZERO,
            slot_filter,
            check_token_expiry_lead: true,
        }
    }
}

pub(super) struct QuotaRefreshLockGuard {
    pub(super) file: File,
}

impl Drop for QuotaRefreshLockGuard {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

fn acquire_quota_refresh_lock(state_root: &Path, timeout: Duration) -> Option<QuotaRefreshLockGuard> {
    let _ = fs::create_dir_all(state_root);
    let path = state_root.join("agy-quota-refresh.lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(&path)
        .ok()?;
    let deadline = Instant::now() + timeout;
    loop {
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Some(QuotaRefreshLockGuard { file });
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

pub(super) fn slot_needs_refresh(
    root: &Path,
    cache: &Value,
    id: &str,
    now_ep: i64,
    opts: &QuotaRefreshOptions,
) -> bool {
    if opts.force {
        return true;
    }
    let sdir = slot_dir(root, id);
    if !slot_has_core_token(&sdir) {
        return false;
    }
    let acct = &cache["accounts"][id];
    // Avoid repeatedly hitting 401 on slots already marked `authFailed` (until re-authenticated
    // or a newer credential file is synced in).
    if slot_is_auth_failed(&sdir, acct) {
        return false;
    }
    let fetched_ep = acct["fetchedEpoch"].as_i64().unwrap_or(0);
    let last_attempt_ep = acct["lastAttemptEpoch"].as_i64().unwrap_or(0);
    if last_attempt_ep > 0
        && !b(acct, "ok")
        && now_ep - last_attempt_ep < opts.failure_backoff_secs
    {
        return false;
    }
    if fetched_ep > 0 && now_ep - fetched_ep < opts.min_interval_secs {
        if opts.check_token_expiry_lead && now_ep - fetched_ep >= DEFAULT_MIN_REFRESH_SECS {
            if let Some(exp_ep) = slot_token_expiry(&sdir).and_then(|ts| iso_epoch(&ts)) {
                if exp_ep > now_ep && exp_ep - now_ep <= TOKEN_EXPIRY_KEEPALIVE_LEAD_SECS {
                    return true;
                }
            }
        }
        return false;
    }
    true
}

/// Core testable singleflight quota refresh:
/// - Skips lock & subprocesses if no target slot is stale (`!force`).
/// - Serializes concurrent callers via `<state>/agy-quota-refresh.lock` with double-check.
/// - Preserves prior entries & `fetchedEpoch` on transient/network failure (setting
///   `lastAttemptEpoch` for 5-minute failure backoff), and marks `authFailedEpoch` on 401.
pub(super) fn refresh_quotas_singleflight_in<F, N>(
    root: &Path,
    state_root: &Path,
    opts: &QuotaRefreshOptions,
    now_fn: N,
    fetch_fn: F,
) -> Res<Value>
where
    F: Fn(&str, &str) -> SlotQuotaFetch + Sync,
    N: Fn() -> i64 + Sync,
{
    let state = load_state(root);
    let mut all_targets: Vec<(String, String)> = Vec::new();
    if let Some(map) = state["accounts"].as_object() {
        let mut keys: Vec<&String> = map.keys().collect();
        keys.sort();
        for id in keys {
            if let Some(ref filter) = opts.slot_filter {
                if !filter.iter().any(|f| f == id) {
                    continue;
                }
            }
            let entry = &map[id];
            let email = s(entry, "email").to_string();
            all_targets.push((id.clone(), email));
        }
    }
    if all_targets.is_empty() {
        return Ok(load_quota_cache_in(state_root));
    }

    // Fast lock-free pre-check.
    let pre_cache = load_quota_cache_in(state_root);
    let pre_now = now_fn();
    if !opts.force
        && !all_targets
            .iter()
            .any(|(id, _)| slot_needs_refresh(root, &pre_cache, id, pre_now, opts))
    {
        return Ok(pre_cache);
    }

    let Some(_refresh_guard) = acquire_quota_refresh_lock(state_root, opts.lock_wait_timeout) else {
        // Lock busy past timeout -> degrade cleanly to existing cache.
        return Ok(load_quota_cache_in(state_root));
    };

    // Double-check after acquiring the singleflight lock.
    let mid_cache = load_quota_cache_in(state_root);
    let mid_now = now_fn();
    let targets: Vec<(String, String)> = all_targets
        .into_iter()
        .filter(|(id, _)| slot_needs_refresh(root, &mid_cache, id, mid_now, opts))
        .collect();
    if targets.is_empty() {
        return Ok(mid_cache);
    }

    let mut results: Vec<SlotQuotaFetch> = Vec::with_capacity(targets.len());
    thread::scope(|sc| {
        let handles: Vec<_> = targets
            .iter()
            .map(|(id, email)| {
                let id_str = id.as_str();
                let email_str = email.as_str();
                let fetch_ref = &fetch_fn;
                sc.spawn(move || fetch_ref(id_str, email_str))
            })
            .collect();
        for h in handles {
            if let Ok(r) = h.join() {
                results.push(r);
            }
        }
    });

    let now_ep = now_fn();
    let now_iso = format_epoch(now_ep, false, "%Y-%m-%dT%H:%M:%SZ");
    let cutoff = now_ep - QUOTA_HISTORY_RETENTION_SECS;

    let _lock = crate::locks::acquire_state(state_root).ok();
    let mut cache = load_quota_cache_in(state_root);
    if !cache["accounts"].is_object() {
        cache["accounts"] = json!({});
    }
    cache["schemaVersion"] = json!(QUOTA_CACHE_SCHEMA_VERSION);
    let any_ok = results.iter().any(|r| r.ok && !r.identity_mismatch);
    if any_ok || cache["updatedEpoch"].as_i64().unwrap_or(0) == 0 {
        cache["updatedAt"] = json!(now_iso);
        cache["updatedEpoch"] = json!(now_ep);
    }

    for res in results {
        let prev_acct = cache["accounts"][&res.id].clone();
        let mut history: Vec<Value> = prev_acct["history"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|pt| pt["epoch"].as_i64().unwrap_or(0) >= cutoff)
            .collect();

        if res.identity_mismatch {
            // Identity mismatch: NEVER store the fetched quota entries or append to history.
            // Preserve prior cached entries/history/timestamp (if any) and mark `identityMismatch`.
            let prev_entries = prev_acct["entries"].as_array().cloned().unwrap_or_default();
            let prev_unknown = prev_acct["unknownLines"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let prev_fetched_at = s(&prev_acct, "fetchedAt").to_string();
            let prev_fetched_ep = prev_acct["fetchedEpoch"].as_i64().unwrap_or(0);
            let (keep_at, keep_ep) = if !prev_fetched_at.is_empty() || prev_fetched_ep > 0 {
                (prev_fetched_at, prev_fetched_ep)
            } else {
                (now_iso.clone(), now_ep)
            };
            let mut acct_doc = json!({
                "fetchedAt": keep_at,
                "fetchedEpoch": keep_ep,
                "lastAttemptEpoch": now_ep,
                "ok": false,
                "identityMismatch": true,
                "mismatchAt": now_iso,
                "error": res.error.unwrap_or_else(|| IDENTITY_MISMATCH_MSG.to_string()),
                "entries": prev_entries,
                "unknownLines": prev_unknown,
                "refreshedCreds": 0,
                "history": history,
            });
            if !res.expected_email.is_empty() {
                acct_doc["expectedEmail"] = json!(res.expected_email);
            }
            if !res.observed_email.is_empty() {
                acct_doc["observedEmail"] = json!(res.observed_email);
            }
            copy_preserved_model_catalog(&prev_acct, &mut acct_doc);
            cache["accounts"][&res.id] = acct_doc;
            continue;
        }

        if !res.ok {
            // Query failed (timeout, network error, 401, etc.):
            // preserve previous entries & `fetchedEpoch` and enter 5m failure backoff.
            let prev_entries = prev_acct["entries"].as_array().cloned().unwrap_or_default();
            let prev_unknown = prev_acct["unknownLines"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let prev_fetched_at = s(&prev_acct, "fetchedAt").to_string();
            let prev_fetched_ep = prev_acct["fetchedEpoch"].as_i64().unwrap_or(0);
            let raw_err = res.error.clone().unwrap_or_else(|| "quota refresh failed".into());
            let err_msg = sanitize_error_for_storage(&raw_err);
            let err_msg = if err_msg.is_empty() {
                "quota refresh failed".to_string()
            } else {
                err_msg
            };
            let mut acct_doc = json!({
                "fetchedAt": prev_fetched_at,
                "fetchedEpoch": prev_fetched_ep,
                "lastAttemptEpoch": now_ep,
                "lastError": err_msg,
                "ok": false,
                "error": err_msg,
                "entries": prev_entries,
                "unknownLines": prev_unknown,
                "refreshedCreds": 0,
                "history": history,
            });
            if is_auth_failure_error(&raw_err) || is_auth_failure_error(&err_msg) {
                acct_doc["authFailedAt"] = json!(now_iso);
                acct_doc["authFailedEpoch"] = json!(now_ep);
            } else if prev_acct["authFailedEpoch"].as_i64().unwrap_or(0) > 0 {
                acct_doc["authFailedAt"] = prev_acct["authFailedAt"].clone();
                acct_doc["authFailedEpoch"] = prev_acct["authFailedEpoch"].clone();
            }
            copy_preserved_model_catalog(&prev_acct, &mut acct_doc);
            cache["accounts"][&res.id] = acct_doc;
            continue;
        }

        if let Some(pt) = build_quota_history_point(now_ep, &res.parsed.entries) {
            let dup = history.last().is_some_and(|prev| {
                (now_ep - prev["epoch"].as_i64().unwrap_or(0)).abs() <= 10
                    && prev["weekly"] == pt["weekly"]
                    && prev["fiveHour"] == pt["fiveHour"]
                    && prev["pools"] == pt["pools"]
            });
            if !dup {
                history.push(pt);
            }
        }
        if history.len() > QUOTA_HISTORY_LIMIT {
            let drop_n = history.len() - QUOTA_HISTORY_LIMIT;
            history.drain(0..drop_n);
        }

        let entries_json: Vec<Value> = res
            .parsed
            .entries
            .iter()
            .map(|e| {
                json!({
                    "pool": e.pool,
                    "window": e.window,
                    "windowLabel": e.window_label,
                    "remainingPct": e.remaining_pct,
                    "resetAt": e.reset_at,
                })
            })
            .collect();

        let mut acct_doc = json!({
            "fetchedAt": now_iso,
            "fetchedEpoch": now_ep,
            "lastAttemptEpoch": now_ep,
            "ok": true,
            "entries": entries_json,
            "unknownLines": res.parsed.unknown_lines,
            "refreshedCreds": res.refreshed_creds,
            "history": history,
        });
        copy_preserved_model_catalog(&prev_acct, &mut acct_doc);
        cache["accounts"][&res.id] = acct_doc;
    }

    save_quota_cache_in(state_root, &cache)?;
    drop(_lock);
    crate::quota_rate::refresh_and_emit_in(state_root, now_ep);
    Ok(cache)
}

pub fn refresh_quotas_singleflight(
    agy_bin_opt: Option<&str>,
    opts: &QuotaRefreshOptions,
) -> Res<Value> {
    let root = accounts_root();
    let state_root = state_dir();
    // Avoid resolving `agy` binary when lock-free check shows cache is already fresh.
    if !opts.force {
        let pre_cache = load_quota_cache_in(&state_root);
        let state = load_state(&root);
        let now_ep = epoch() as i64;
        let any_stale = state["accounts"]
            .as_object()
            .into_iter()
            .flat_map(|m| m.keys())
            .filter(|id| {
                opts.slot_filter
                    .as_ref()
                    .is_none_or(|f| f.iter().any(|x| x == *id))
            })
            .any(|id| slot_needs_refresh(&root, &pre_cache, id, now_ep, opts));
        if !any_stale {
            return Ok(pre_cache);
        }
    }
    let agy_bin = resolve_agy_bin(agy_bin_opt)?;
    let real_home = home();
    let timeout_secs = quota_timeout_secs();
    refresh_quotas_singleflight_in(
        &root,
        &state_root,
        opts,
        || epoch() as i64,
        |id, email| fetch_quota_for_slot(&agy_bin, &real_home, &root, id, email, timeout_secs),
    )
}

/// Refresh real quota for all configured `agy` account slots via `agy -p /usage </dev/null`
/// (forced, used by manual `--quota` / TUI `Q`).
pub fn refresh_all_quotas(agy_bin_opt: Option<&str>) -> Res<Value> {
    refresh_quotas_singleflight(agy_bin_opt, &QuotaRefreshOptions::forced())
}

/// Singleflight refresh only for slots whose cached `fetchedEpoch` is older than `refreshMinutes`
/// (default 15m), used by TUI periodic refresh and new-session auto-switch.
pub fn refresh_stale_quotas(
    agy_bin_opt: Option<&str>,
    slot_filter: Option<Vec<String>>,
) -> Res<Value> {
    let cfg = load_agy_auto_switch_config();
    let min_secs = (cfg.refresh_minutes as i64 * 60).max(DEFAULT_MIN_REFRESH_SECS);
    refresh_quotas_singleflight(
        agy_bin_opt,
        &QuotaRefreshOptions::auto_stale(min_secs, slot_filter),
    )
}

/// Find healthy configured slots (optionally excluding `exclude_id`) that are due for
/// conservative periodic keepalive (`BACKUP_KEEPALIVE_INTERVAL_SECS` or imminent token expiry).
pub fn find_due_keepalive_slots(
    root: &Path,
    state: &Value,
    cache: &Value,
    exclude_id: Option<&str>,
    now_ep: i64,
    keepalive_interval_secs: i64,
) -> Vec<String> {
    let opts = QuotaRefreshOptions::backup_keepalive(keepalive_interval_secs, None);
    let mut due = Vec::new();
    if let Some(map) = state["accounts"].as_object() {
        let mut keys: Vec<&String> = map.keys().collect();
        keys.sort();
        for id in keys {
            if exclude_id.is_some_and(|ex| ex == id.as_str()) {
                continue;
            }
            if slot_needs_refresh(root, cache, id, now_ep, &opts) {
                due.push(id.clone());
            }
        }
    }
    due
}

/// Core testable singleflight keepalive for idle healthy backup slots:
/// refreshes only slots due under `keepalive_interval_secs` (or imminent token expiry),
/// skips `authFailed` / missing-token / recently-refreshed slots, writes back refreshed
/// OAuth credentials under `.lock` + `login_gen`, and marks `authFailedEpoch` on 401.
#[allow(dead_code)]
pub(super) fn refresh_backup_slots_keepalive_in<F, N>(
    root: &Path,
    state_root: &Path,
    exclude_id: Option<&str>,
    keepalive_interval_secs: i64,
    now_fn: N,
    fetch_fn: F,
) -> Res<Value>
where
    F: Fn(&str, &str) -> SlotQuotaFetch + Sync,
    N: Fn() -> i64 + Sync,
{
    let state = load_state(root);
    let pre_cache = load_quota_cache_in(state_root);
    let due = find_due_keepalive_slots(
        root,
        &state,
        &pre_cache,
        exclude_id,
        now_fn(),
        keepalive_interval_secs,
    );
    if due.is_empty() {
        return Ok(pre_cache);
    }
    let opts = QuotaRefreshOptions::backup_keepalive(keepalive_interval_secs, Some(due));
    refresh_quotas_singleflight_in(root, state_root, &opts, now_fn, fetch_fn)
}

/// Spawn a detached background `delegate _agy-keepalive-refresh` so long-idle healthy backup
/// slots refresh their OAuth tokens asynchronously without delaying session dispatch or
/// touching active session overlays / prompt caches.
pub fn spawn_background_keepalive_refresh() {
    let mut c = Command::new(script());
    c.arg("_agy-keepalive-refresh")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env_remove("DELEGATE_LANE_HELD");
    group(&mut c);
    let _ = c.spawn();
}

/// Hidden detached worker entrypoint: `delegate _agy-keepalive-refresh`.
/// Uses `LOCK_NB` singleflight lock; exits 0 immediately if another refresh is active.
pub fn refresh_keepalive_worker_command(_args: &[String]) -> Res<i32> {
    let opts = QuotaRefreshOptions::backup_keepalive(BACKUP_KEEPALIVE_INTERVAL_SECS, None);
    let _ = refresh_quotas_singleflight(None, &opts);
    Ok(0)
}

type QuotaEntrySig = (String, String, String, i64, String);

fn quota_entries_signature(quota: &Value) -> Option<Vec<QuotaEntrySig>> {
    let arr = quota["entries"].as_array()?;
    if arr.is_empty() {
        return None;
    }
    let mut sig: Vec<QuotaEntrySig> = arr
        .iter()
        .map(|e| {
            let pct_x100 = (e["remainingPct"].as_f64().unwrap_or(0.0) * 100.0).round() as i64;
            (
                s(e, "pool").to_string(),
                s(e, "window").to_string(),
                s(e, "windowLabel").to_string(),
                pct_x100,
                s(e, "resetAt").to_string(),
            )
        })
        .collect();
    sig.sort();
    Some(sig)
}

/// Detect groups of 2+ account slots whose quota `entries` are identical entry-by-entry
/// (including `resetAt`). Weekly reset timestamps are per-account, so identical entries across
/// slots strongly indicate cross-account quota contamination.
pub(super) fn find_duplicate_quota_slot_groups(accounts: &[Value]) -> Vec<Vec<String>> {
    let mut by_sig: BTreeMap<Vec<QuotaEntrySig>, Vec<String>> = BTreeMap::new();
    for item in accounts {
        let id = s(item, "id");
        if id.is_empty() || !item["quota"].is_object() {
            continue;
        }
        if let Some(sig) = quota_entries_signature(&item["quota"]) {
            by_sig.entry(sig).or_default().push(id.to_string());
        }
    }
    let mut groups: Vec<Vec<String>> = by_sig
        .into_values()
        .filter(|ids| ids.len() >= 2)
        .map(|mut ids| {
            ids.sort();
            ids
        })
        .collect();
    groups.sort();
    groups
}

