use super::*;

/// Canonical quota pools returned by `agy -p /usage`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum QuotaPool {
    Gemini,
    ClaudeGpt,
}

impl QuotaPool {
    pub const ALL: [QuotaPool; 2] = [QuotaPool::Gemini, QuotaPool::ClaudeGpt];

    pub fn key(self) -> &'static str {
        match self {
            QuotaPool::Gemini => "gemini",
            QuotaPool::ClaudeGpt => "claude_gpt",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            QuotaPool::Gemini => "Gemini Models",
            QuotaPool::ClaudeGpt => "Claude and GPT models",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            QuotaPool::Gemini => "Gemini",
            QuotaPool::ClaudeGpt => "Claude/GPT",
        }
    }
}

/// Classify a `/usage` pool name (e.g. `"Gemini Models"`, `"Claude and GPT models"`) into a canonical `QuotaPool`.
pub fn classify_quota_pool_name(pool: &str) -> Option<QuotaPool> {
    let p = pool.trim().to_ascii_lowercase();
    if p.contains("gemini") {
        Some(QuotaPool::Gemini)
    } else if p.contains("claude") || p.contains("gpt") {
        Some(QuotaPool::ClaudeGpt)
    } else {
        None
    }
}

/// Single canonical classifier mapping a model string/alias (e.g. `"agy/gemini-4-neon"`,
/// `"agy/claude-opus-4-6-thinking"`, `"carbon"`, `"hydrogen"`, `"haiku"`, `"codex"`) to its quota pool.
pub fn classify_model_pool(model: &str) -> Option<QuotaPool> {
    let m = model.trim().to_ascii_lowercase();
    if m.is_empty() {
        return None;
    }
    let id = m.rsplit('/').next().unwrap_or(&m);
    if ["claude", "gpt", "sonnet", "opus", "haiku", "codex"]
        .iter()
        .any(|k| id.contains(k) || m.contains(k))
    {
        return Some(QuotaPool::ClaudeGpt);
    }
    if m.contains("gemini")
        || ["gemini", "neon", "carbon", "hydrogen", "flash", "pro"]
            .iter()
            .any(|k| id.contains(k))
    {
        return Some(QuotaPool::Gemini);
    }
    None
}

/// Unified matcher used by `agy_accounts`, `usage`, and `review` to check whether a model
/// belongs to a `/usage` quota pool.
#[cfg(test)]
pub fn model_matches_pool(model: &str, pool: &str) -> bool {
    match (classify_model_pool(model), classify_quota_pool_name(pool)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// Three-tier quota health for auto-switch hysteresis: Green > Yellow > Red.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum QuotaTier {
    Red = 0,
    Yellow = 1,
    Green = 2,
}

impl QuotaTier {
    pub fn as_str(self) -> &'static str {
        match self {
            QuotaTier::Green => "green",
            QuotaTier::Yellow => "yellow",
            QuotaTier::Red => "red",
        }
    }

    pub fn label_zh(self) -> &'static str {
        match self {
            QuotaTier::Green => "绿",
            QuotaTier::Yellow => "黄",
            QuotaTier::Red => "红",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QuotaWindow {
    FiveHour,
    Weekly,
}

#[derive(Debug, Clone, PartialEq)]
pub enum QuotaEta {
    /// Window not started (100% / resetAt=1970-01-01), already reset, stale cache,
    /// missing resetAt, or too early in the current cycle to extrapolate safely.
    Insufficient {
        reason: &'static str,
        elapsed_mins: Option<u64>,
    },
    /// No active burn on this pool right now.
    Idle,
    /// Projected to last past `resetAt` (or negligible weekly drop < 3%).
    SafeBeforeReset {
        basis_label: String,
    },
    /// Projected to deplete before `resetAt`.
    DepletesIn {
        fast_m: u64,
        mid_m: u64,
        /// `None` when the slow/optimistic bound reaches or exceeds `resetAt` (`~重置前`).
        slow_m: Option<u64>,
        /// True when all Step ⑤ alarm gates pass (`k_run > 0`, `mid < 0.85 * reset`, pct/rate gate).
        alert: bool,
        basis_label: String,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunningPoolCounts {
    pub writers: usize,
    pub total: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PoolQuotaState {
    pub tier: QuotaTier,
    pub raw_five_hour_pct: Option<f64>,
    pub eff_five_hour_pct: Option<f64>,
    pub weekly_pct: Option<f64>,
    pub observed_five_hour_pct: Option<f64>,
    pub observed_weekly_pct: Option<f64>,
    pub reset_in_five_hour_secs: Option<i64>,
    pub reset_in_weekly_secs: Option<i64>,
    pub running_writers: usize,
    pub running_all: usize,
    pub passive_exhausted: bool,
    pub unknown: bool,
    pub cache_age_secs: Option<i64>,
    pub eta_five_hour: QuotaEta,
    pub eta_weekly: QuotaEta,
}

impl PoolQuotaState {
    pub fn to_quota_json(&self) -> Value {
        let mut obj = Map::new();
        if let Some(v) = self.eff_five_hour_pct {
            obj.insert("5h".into(), json!((v * 10.0).round() / 10.0));
        }
        if let Some(v) = self.raw_five_hour_pct {
            if self.running_writers > 0 {
                obj.insert("raw5h".into(), json!((v * 10.0).round() / 10.0));
            }
        }
        if let Some(v) = self.weekly_pct {
            obj.insert("7d".into(), json!((v * 10.0).round() / 10.0));
        }
        obj.insert("tier".into(), json!(self.tier.as_str()));
        if self.running_writers > 0 {
            obj.insert("runningWriters".into(), json!(self.running_writers));
        }
        if self.passive_exhausted {
            obj.insert("passiveExhausted".into(), json!(true));
        }
        Value::Object(obj)
    }

    pub fn window_eta_json(&self, pool_name: &str, window: &str) -> Option<Value> {
        let (eta, raw_pct, eff_pct, reset_secs) = match window {
            "fiveHour" => (
                &self.eta_five_hour,
                self.raw_five_hour_pct.or(self.observed_five_hour_pct),
                self.eff_five_hour_pct.or(self.observed_five_hour_pct),
                self.reset_in_five_hour_secs,
            ),
            "weekly" => (
                &self.eta_weekly,
                self.weekly_pct.or(self.observed_weekly_pct),
                self.weekly_pct.or(self.observed_weekly_pct),
                self.reset_in_weekly_secs,
            ),
            _ => return None,
        };
        if raw_pct.is_none() && matches!(eta, QuotaEta::Insufficient { reason: "no_data", .. }) {
            return None;
        }
        let mut obj = Map::new();
        obj.insert("pool".into(), json!(pool_name));
        obj.insert("source".into(), json!("real"));
        obj.insert("tier".into(), json!(self.tier.as_str()));
        obj.insert("runningWriters".into(), json!(self.running_writers));
        obj.insert("runningCount".into(), json!(self.running_all));
        if let Some(p) = raw_pct {
            obj.insert("remainingPct".into(), json!((p * 100.0).round() / 100.0));
        }
        if let Some(ep) = eff_pct {
            obj.insert("effectivePct".into(), json!((ep * 100.0).round() / 100.0));
        }
        if let Some(rs) = reset_secs.filter(|&s| s > 0) {
            obj.insert("resetInSeconds".into(), json!(rs));
        }
        match eta {
            QuotaEta::Insufficient {
                reason,
                elapsed_mins,
            } => {
                obj.insert("status".into(), json!("insufficient"));
                obj.insert("reason".into(), json!(reason));
                if let Some(em) = elapsed_mins {
                    obj.insert("elapsedMinutes".into(), json!(em));
                }
            }
            QuotaEta::Idle => {
                obj.insert("status".into(), json!("idle"));
            }
            QuotaEta::SafeBeforeReset { basis_label } => {
                obj.insert("status".into(), json!("safe"));
                obj.insert("basis".into(), json!(basis_label));
            }
            QuotaEta::DepletesIn {
                fast_m,
                mid_m,
                slow_m,
                alert,
                basis_label,
            } => {
                obj.insert("status".into(), json!("depletes"));
                obj.insert("alert".into(), json!(alert));
                obj.insert("fastMinutes".into(), json!(fast_m));
                obj.insert("midMinutes".into(), json!(mid_m));
                if let Some(sm) = slow_m {
                    obj.insert("slowMinutes".into(), json!(sm));
                }
                obj.insert("basis".into(), json!(basis_label));
            }
        }
        Some(Value::Object(obj))
    }

    pub(super) fn format_short(&self) -> String {
        if self.passive_exhausted {
            return "被动耗尽(0%)".to_string();
        }
        if self.unknown {
            return "未知".to_string();
        }
        let mut parts = Vec::new();
        if let Some(eff) = self.eff_five_hour_pct {
            if self.running_writers > 0 {
                if let Some(raw) = self.raw_five_hour_pct {
                    parts.push(format!(
                        "有效5h {:.0}%({:.0}%-{}写手)",
                        eff, raw, self.running_writers
                    ));
                } else {
                    parts.push(format!("有效5h {:.0}%", eff));
                }
            } else {
                parts.push(format!("5h {:.0}%", eff));
            }
        }
        if let Some(wk) = self.weekly_pct {
            parts.push(format!("7d {:.0}%", wk));
        }
        if parts.is_empty() {
            "未知".to_string()
        } else {
            parts.join(" / ")
        }
    }
}

pub fn auto_switch_state_path_in(state_root: &Path) -> PathBuf {
    state_root.join("agy-auto-switch.json")
}

pub fn load_pool_current_in(state_root: &Path) -> BTreeMap<QuotaPool, String> {
    let mut out = BTreeMap::new();
    let doc = json(auto_switch_state_path_in(state_root));
    let Some(map) = doc["poolCurrent"].as_object() else {
        return out;
    };
    for pool in QuotaPool::ALL {
        if let Some(id) = map
            .get(pool.key())
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            out.insert(pool, id.to_string());
        }
    }
    out
}

pub fn save_pool_current_in(state_root: &Path, map: &BTreeMap<QuotaPool, String>) -> Res<()> {
    let _lock = crate::locks::acquire_state(state_root).ok();
    let mut pc = Map::new();
    for (pool, id) in map {
        if !id.trim().is_empty() {
            pc.insert(pool.key().to_string(), json!(id.trim()));
        }
    }
    let doc = json!({
        "schemaVersion": 1,
        "updatedAt": iso(),
        "poolCurrent": Value::Object(pc),
    });
    let path = auto_switch_state_path_in(state_root);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    write_json(&path, &doc)
}

pub fn set_pool_current_in(state_root: &Path, pool: QuotaPool, account_id: &str) -> Res<()> {
    let _lock = crate::locks::acquire_state(state_root).ok();
    let mut map = load_pool_current_in(state_root);
    map.insert(pool, account_id.to_string());
    let mut pc = Map::new();
    for (p, id) in &map {
        pc.insert(p.key().to_string(), json!(id));
    }
    let doc = json!({
        "schemaVersion": 1,
        "updatedAt": iso(),
        "poolCurrent": Value::Object(pc),
    });
    let path = auto_switch_state_path_in(state_root);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    write_json(&path, &doc)
}

pub fn set_all_pool_currents_in(state_root: &Path, account_id: &str) -> Res<()> {
    let mut map = BTreeMap::new();
    for pool in QuotaPool::ALL {
        map.insert(pool, account_id.to_string());
    }
    save_pool_current_in(state_root, &map)
}

pub fn clear_pool_current_slot_in(state_root: &Path, removed_id: &str) -> Res<()> {
    let _lock = crate::locks::acquire_state(state_root).ok();
    let mut map = load_pool_current_in(state_root);
    let before = map.len();
    map.retain(|_, v| v != removed_id);
    if map.len() != before {
        let mut pc = Map::new();
        for (p, id) in &map {
            pc.insert(p.key().to_string(), json!(id));
        }
        let doc = json!({
            "schemaVersion": 1,
            "updatedAt": iso(),
            "poolCurrent": Value::Object(pc),
        });
        let path = auto_switch_state_path_in(state_root);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        write_json(&path, &doc)?;
    }
    Ok(())
}

/// Whether `accounts.json` is currently in `auto` selection mode.
/// Backward compatible: legacy files without `"mode"` default to fixed mode (`false`).
pub fn is_auto_mode_state(state: &Value) -> bool {
    s(state, "mode") == AUTO_ACCOUNT_ID || s(state, "active") == AUTO_ACCOUNT_ID
}

pub fn is_auto_mode_enabled() -> bool {
    let root = accounts_root();
    if !accounts_meta_path(&root).is_file() {
        return false;
    }
    is_auto_mode_state(&load_state(&root))
}

/// Return the current effective account slot for `model`'s quota pool:
/// uses persisted `poolCurrent[pool]` when in `auto` mode and valid, falling back to `active`.
pub fn current_account_for_model(model: &str) -> Option<String> {
    current_account_for_model_in(&accounts_root(), &state_dir(), model)
}

pub fn current_account_for_model_in(
    root: &Path,
    state_root: &Path,
    model: &str,
) -> Option<String> {
    let state = load_state(root);
    let active = state["active"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if !is_auto_mode_state(&state) {
        return active;
    }
    if let Some(pool) = classify_model_pool(model) {
        let pool_cur = load_pool_current_in(state_root);
        if let Some(id) = pool_cur.get(&pool) {
            if state["accounts"].get(id.as_str()).is_some() {
                return Some(id.clone());
            }
        }
    }
    active
}

/// Strict quota-exhaustion detector for passive marking & mid-run handoff.
/// Explicitly EXCLUDES transient HTTP 429 / RPM rate limits / capacity blips so an occasional
/// rate limit never falsely marks a healthy account as 0% exhausted.
pub fn is_quota_exhausted_error(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    let transient_rate_limit = [
        "rate limit",
        "rate_limit",
        "too many requests",
        "requests per minute",
        "per minute",
        " rpm",
        "(rpm",
        " tpm",
        "(tpm",
        "retry after",
        "try again in",
    ]
    .iter()
    .any(|m| lower.contains(m));

    // Unambiguous hard quota exhaustion markers.
    let hard_markers = [
        "insufficient_quota",
        "quota exceeded",
        "quota_exceeded",
        "quota exhausted",
        "quota_exhausted",
        "quota reached",
        "quota_reached",
        "quota limit",
        "quota will reset",
        "exceeded your current quota",
        "out of quota",
        "no quota remaining",
        "insufficient credit",
        "insufficient_credit",
        "five hour limit",
        "weekly limit",
        "usage limit",
    ];
    if hard_markers.iter().any(|m| lower.contains(m)) {
        return true;
    }
    if !transient_rate_limit
        && lower.contains("resource_exhausted")
        && (lower.contains("quota")
            || lower.contains("resets in")
            || lower.contains("upgrade your subscription"))
    {
        return true;
    }
    if !transient_rate_limit
        && !lower.contains("429")
        && (lower.contains("resource_exhausted") || lower.contains("limit reached"))
    {
        return true;
    }
    false
}

/// Detect OAuth / 401 authentication failure text from `/usage` or `agy` run errors.
pub fn is_auth_failure_error(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    let has_401 = lower.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| w == "401");
    has_401
        || [
            "unauthorized",
            "unauthenticated",
            "invalid_grant",
            "token has been expired or revoked",
            "invalid credentials",
            "login required",
            "invalid api key",
            "authentication failed",
        ]
        .iter()
        .any(|m| lower.contains(m))
}

/// Inspect `run/events.jsonl` (for `attempt`) and `run/stderr.log` to determine whether the
/// attempt ended due to a hard quota-exhaustion error (strictly excluding transient 429).
pub fn attempt_quota_exhausted_error(run: &Path, attempt: i64) -> Option<String> {
    let evs = crate::runs::events(run);
    let mut saw_attempt = false;
    for ev in evs.iter().rev() {
        if ev.get("attempt").and_then(Value::as_i64) == Some(attempt) {
            saw_attempt = true;
            if s(ev, "e") == "turn_error" {
                let detail = s(ev, "detail");
                if is_quota_exhausted_error(detail) {
                    return Some(detail.to_string());
                }
            }
        }
    }
    if !saw_attempt {
        if let Some(ev) = evs.iter().rev().find(|ev| s(ev, "e") == "turn_error") {
            let detail = s(ev, "detail");
            if is_quota_exhausted_error(detail) {
                return Some(detail.to_string());
            }
        }
    }
    let stderr_txt = read(run.join("stderr.log"));
    let tail: String = stderr_txt
        .lines()
        .rev()
        .take(8)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n");
    if is_quota_exhausted_error(&tail) {
        return Some(clip(tail.trim(), 300));
    }
    None
}

fn has_ascii_token(lower: &str, token: &str) -> bool {
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|w| w == token)
}

/// Unified fail-closed exclusion check for `agy` 404 auto-retry: returns true for auth failures
/// (`401`/`403`), quota/rate limits (`429`), and model-missing errors.
fn is_agy_404_excluded_error(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    is_auth_failure_error(&lower)
        || has_ascii_token(&lower, "403")
        || lower.contains("forbidden")
        || lower.contains("permission_denied")
        || lower.contains("permission denied")
        || is_quota_exhausted_error(&lower)
        || has_ascii_token(&lower, "429")
        || lower.contains("resource_exhausted")
        || lower.contains("too many requests")
        || lower.contains("rate limit")
        || is_unrecognized_model_error(&lower)
        || lower.contains("model not found")
        || lower.contains("no such model")
        || lower.contains("unknown model")
        || lower.contains("unsupported model")
}

fn is_generic_turn_error_placeholder(detail: &str) -> bool {
    matches!(
        detail.trim().to_ascii_lowercase().as_str(),
        "" | "error" | "failed" | "unknown"
    )
}

/// Strictly detect transient upstream `agy` server `NOT_FOUND (code 404)` entity-not-found errors
/// (fail-closed per P7):
/// - Matches `NOT_FOUND (code 404)` or `AGY_ERROR` payloads with `"status":"NOT_FOUND"` and
///   `"error_code":404`.
/// - Explicitly excludes auth failures (`401`/`403`), quota/rate limits (`429`), model-missing
///   errors, and ordinary/generic `404` text.
pub fn is_agy_entity_not_found_404_error(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if is_agy_404_excluded_error(&lower) {
        return false;
    }
    if lower.contains("not_found (code 404)") {
        return true;
    }
    if let Some(pos) = lower.find("agy_error") {
        let rest = &trimmed[pos..];
        if let Some(brace) = rest.find('{') {
            let candidate = &rest[brace..];
            if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(candidate) {
                let status_ok = obj
                    .get("status")
                    .and_then(Value::as_str)
                    .is_some_and(|st| st.eq_ignore_ascii_case("NOT_FOUND"));
                let code_ok = obj.get("error_code").and_then(Value::as_i64) == Some(404);
                if status_ok && code_ok {
                    return true;
                }
            }
        }
        // Fallback for `AGY_ERROR: {...}` truncated by event clipping.
        let compact: String = lower[pos..]
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .collect();
        let has_status = compact.contains("\"status\":\"not_found\"");
        let has_code = compact.contains("\"error_code\":404,")
            || compact.contains("\"error_code\":404}")
            || compact.ends_with("\"error_code\":404");
        if has_status && has_code {
            return true;
        }
    }
    false
}

/// Inspect `run/events.jsonl` (for `attempt`) and `run/stderr.log` tail to determine whether the
/// attempt ended due to an upstream `agy` `NOT_FOUND (code 404)` error (fail-closed per P7).
pub fn attempt_agy_404_error(run: &Path, attempt: i64) -> Option<String> {
    let evs = crate::runs::events(run);
    let mut saw_attempt = false;
    for ev in evs.iter().rev() {
        if ev.get("attempt").and_then(Value::as_i64) == Some(attempt) {
            saw_attempt = true;
            if s(ev, "e") == "turn_error" {
                let detail = s(ev, "detail");
                if is_agy_entity_not_found_404_error(detail) {
                    return Some(clip(detail.trim(), 300));
                }
                if is_agy_404_excluded_error(detail)
                    || !is_generic_turn_error_placeholder(detail)
                {
                    return None;
                }
            }
        }
    }
    if !saw_attempt {
        if let Some(ev) = evs.iter().rev().find(|ev| s(ev, "e") == "turn_error") {
            let detail = s(ev, "detail");
            if is_agy_entity_not_found_404_error(detail) {
                return Some(clip(detail.trim(), 300));
            }
            if is_agy_404_excluded_error(detail)
                || !is_generic_turn_error_placeholder(detail)
            {
                return None;
            }
        }
    }
    let stderr_txt = read(run.join("stderr.log"));
    let tail_lines: Vec<&str> = stderr_txt
        .lines()
        .rev()
        .take(8)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let tail = tail_lines.join("\n");
    // Fail-closed: if ANY excluded error (401/403/429/quota/model-missing) appears in the
    // stderr tail, never skip past it to match an older 404 line.
    if is_agy_404_excluded_error(&tail) {
        return None;
    }
    if let Some(line) = tail_lines
        .iter()
        .rev()
        .find(|line| is_agy_entity_not_found_404_error(line))
    {
        return Some(clip(line.trim(), 300));
    }
    if is_agy_entity_not_found_404_error(&tail) {
        return Some(clip(tail.trim(), 300));
    }
    None
}


/// Soft-mark `account_id`'s `fiveHour` entry for `model`'s quota pool as passively exhausted (0%)
/// in `<state>/agy-quota.json`. Preserves `weekly`, `history`, and account-level `fetchedEpoch`.
/// Synthesizes `resetAt = now + 15m` when no future `resetAt` is already cached.
pub fn mark_slot_quota_exhausted_passive_in(
    state_root: &Path,
    account_id: &str,
    model: &str,
    now_ep: i64,
) -> Res<()> {
    let account_id = account_id.trim();
    if account_id.is_empty() {
        return Ok(());
    }
    let Some(pool) = classify_model_pool(model) else {
        return Ok(());
    };
    let _lock = crate::locks::acquire_state(state_root).ok();
    let mut cache = load_quota_cache_in(state_root);
    if !cache["accounts"].is_object() {
        cache["accounts"] = json!({});
    }
    let acct = cache["accounts"]
        .as_object_mut()
        .unwrap()
        .entry(account_id.to_string())
        .or_insert_with(|| {
            json!({
                "fetchedAt": "",
                "fetchedEpoch": 0,
                "ok": true,
                "entries": [],
                "unknownLines": [],
                "refreshedCreds": 0,
                "history": [],
            })
        });
    if !acct["entries"].is_array() {
        acct["entries"] = json!([]);
    }
    let synth_reset = format_epoch(now_ep + PASSIVE_SYNTH_RESET_SECS, false, "%Y-%m-%dT%H:%M:%SZ");
    let entries = acct["entries"].as_array_mut().unwrap();
    let mut updated = false;
    for entry in entries.iter_mut() {
        if classify_quota_pool_name(s(entry, "pool")) == Some(pool)
            && s(entry, "window") == "fiveHour"
        {
            let existing_reset = s(entry, "resetAt").to_string();
            let keep_reset = iso_epoch(&existing_reset).is_some_and(|rep| rep > now_ep);
            entry["remainingPct"] = json!(0.0);
            entry["source"] = json!("passive_error");
            entry["fetchedEpoch"] = json!(now_ep);
            if !keep_reset {
                entry["resetAt"] = json!(&synth_reset);
            }
            updated = true;
        }
    }
    if !updated {
        entries.push(json!({
            "pool": pool.label(),
            "window": "fiveHour",
            "windowLabel": "Five Hour Limit Remaining",
            "remainingPct": 0.0,
            "resetAt": synth_reset,
            "source": "passive_error",
            "fetchedEpoch": now_ep,
        }));
    }
    save_quota_cache_in(state_root, &cache)
}

pub fn mark_slot_quota_exhausted_passive(
    account_id: &str,
    model: &str,
    now_ep: i64,
) -> Res<()> {
    mark_slot_quota_exhausted_passive_in(&state_dir(), account_id, model, now_ep)
}

/// Record OAuth/401 auth failure timestamp on `account_id` in `<state>/agy-quota.json` so
/// auto-switch excludes this broken slot until credentials are updated or `/usage` succeeds.
pub fn mark_slot_auth_failed_in(
    state_root: &Path,
    account_id: &str,
    now_ep: i64,
    reason: &str,
) -> Res<()> {
    let account_id = account_id.trim();
    if account_id.is_empty() {
        return Ok(());
    }
    let _lock = crate::locks::acquire_state(state_root).ok();
    let mut cache = load_quota_cache_in(state_root);
    if !cache["accounts"].is_object() {
        cache["accounts"] = json!({});
    }
    let now_iso = format_epoch(now_ep, false, "%Y-%m-%dT%H:%M:%SZ");
    let acct = cache["accounts"]
        .as_object_mut()
        .unwrap()
        .entry(account_id.to_string())
        .or_insert_with(|| {
            json!({
                "fetchedAt": "",
                "fetchedEpoch": 0,
                "ok": false,
                "entries": [],
                "unknownLines": [],
                "refreshedCreds": 0,
                "history": [],
            })
        });
    acct["authFailedAt"] = json!(now_iso);
    acct["authFailedEpoch"] = json!(now_ep);
    let clean_reason = sanitize_error_for_storage(reason);
    if !clean_reason.is_empty() {
        acct["lastError"] = json!(clean_reason);
        acct["error"] = json!(clean_reason);
    }
    save_quota_cache_in(state_root, &cache)
}

pub fn mark_slot_auth_failed(account_id: &str, now_ep: i64, reason: &str) -> Res<()> {
    mark_slot_auth_failed_in(&state_dir(), account_id, now_ep, reason)
}

/// Atomically clear `authFailedEpoch`, `authFailedAt`, `lastError`, and `error` for a slot
/// in `<state>/agy-quota.json` (called immediately after successful OAuth re-login).
pub fn clear_slot_auth_failed_in(state_root: &Path, account_id: &str) -> Res<bool> {
    let account_id = account_id.trim();
    if account_id.is_empty() {
        return Ok(false);
    }
    let _lock = crate::locks::acquire_state(state_root).ok();
    let mut cache = load_quota_cache_in(state_root);
    let Some(acct) = cache["accounts"]
        .as_object_mut()
        .and_then(|m| m.get_mut(account_id))
        .and_then(Value::as_object_mut)
    else {
        return Ok(false);
    };
    let mut changed = false;
    for key in ["authFailedEpoch", "authFailedAt", "lastError", "error"] {
        if acct.remove(key).is_some() {
            changed = true;
        }
    }
    if changed {
        save_quota_cache_in(state_root, &cache)?;
    }
    Ok(changed)
}

pub(super) fn slot_is_auth_failed(sdir: &Path, acct_quota: &Value) -> bool {
    let auth_ep = acct_quota["authFailedEpoch"].as_i64().unwrap_or(0);
    if auth_ep <= 0 {
        return false;
    }
    if b(acct_quota, "ok") && acct_quota["fetchedEpoch"].as_i64().unwrap_or(0) > auth_ep {
        return false;
    }
    // If any core credential file was updated after `authFailedEpoch`, treat as recovered.
    for cf in CRED_FILES.iter().filter(|c| c.is_core_token) {
        let p = sdir.join(cf.slot_name);
        if let Ok(meta) = fs::metadata(&p) {
            if let Ok(mtime) = meta.modified() {
                if let Ok(dur) = mtime.duration_since(std::time::UNIX_EPOCH) {
                    if dur.as_secs() as i64 > auth_ep {
                        return false;
                    }
                }
            }
        }
    }
    true
}

/// Check whether a slot is structurally healthy and eligible as an auto-switch candidate.
pub fn check_slot_health(
    root: &Path,
    state: &Value,
    quota_cache: &Value,
    id: &str,
) -> Result<(), String> {
    if state["accounts"].get(id).is_none() {
        return Err("原槽位已删除".to_string());
    }
    let sdir = slot_dir(root, id);
    if !sdir.is_dir() {
        return Err("原槽位已删除".to_string());
    }
    if !slot_has_core_token(&sdir) {
        return Err("凭据失效".to_string());
    }
    let expected_email = s(&state["accounts"][id], "email").trim().to_string();
    let mut valid_core = 0usize;
    for cf in CRED_FILES {
        let p = sdir.join(cf.slot_name);
        let Ok(bytes) = fs::read(&p) else {
            continue;
        };
        if bytes.is_empty() {
            continue;
        }
        if !expected_email.is_empty() {
            if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
                let file_email = match cf.slot_name {
                    "google_accounts.json" => v.get("active").and_then(Value::as_str),
                    "jetski-standalone-oauth-token"
                    | "antigravity-cli-oauth-token"
                    | "antigravity-oauth-token" => v.get("id_token_email").and_then(Value::as_str),
                    _ => None,
                };
                if let Some(actual) = file_email.map(str::trim).filter(|s| !s.is_empty()) {
                    if !actual.eq_ignore_ascii_case(&expected_email) {
                        return Err("身份校验失败".to_string());
                    }
                }
            }
        }
        if cf.is_core_token && cred_file_valid_for_email(cf, &bytes, &expected_email) {
            valid_core += 1;
        }
    }
    if valid_core == 0 {
        return Err("凭据失效".to_string());
    }
    let acct_quota = &quota_cache["accounts"][id];
    if acct_quota.is_object() {
        if b(acct_quota, "identityMismatch") {
            return Err("身份校验失败".to_string());
        }
        if slot_is_auth_failed(&sdir, acct_quota) {
            return Err("登录失效(401)".to_string());
        }
    }
    Ok(())
}

pub(crate) fn extract_pool_window_history(
    acct_quota: &Value,
    pool: QuotaPool,
    window: QuotaWindow,
) -> Vec<(i64, f64, Option<i64>)> {
    let (win_key, reset_key) = match window {
        QuotaWindow::FiveHour => ("fiveHour", "fiveHourResetEp"),
        QuotaWindow::Weekly => ("weekly", "weeklyResetEp"),
    };
    let mut pts: Vec<(i64, f64, Option<i64>)> = Vec::new();
    let Some(hist) = acct_quota["history"].as_array() else {
        return pts;
    };
    for item in hist {
        let ep = item["epoch"].as_i64().unwrap_or(0);
        if ep <= 0 {
            continue;
        }
        let mut pct_opt: Option<f64> = None;
        let mut rep_opt: Option<i64> = None;
        if let Some(pools_obj) = item["pools"].as_object() {
            for (pname, pval) in pools_obj {
                if classify_quota_pool_name(pname) != Some(pool) {
                    continue;
                }
                if let Some(v) = pval[win_key].as_f64().filter(|v| v.is_finite()) {
                    let take = pct_opt.is_none_or(|cur| v < cur);
                    if take {
                        pct_opt = Some(v);
                        rep_opt = pval[reset_key].as_i64();
                    }
                }
            }
        }
        if let Some(pct) = pct_opt {
            pts.push((ep, pct, rep_opt));
        }
    }
    pts.sort_by_key(|(ep, _, _)| *ep);
    pts
}

#[allow(clippy::too_many_arguments)]
fn compute_window_eta(
    acct_quota: &Value,
    pool: QuotaPool,
    window: QuotaWindow,
    obs_meta: Option<(f64, i64, Option<i64>)>,
    eff_pct_override: Option<f64>,
    passive_exhausted: bool,
    passive_reset_ep: Option<i64>,
    k_run: usize,
    is_selected_for_pool: bool,
    now_ep: i64,
) -> QuotaEta {
    if passive_exhausted && window == QuotaWindow::FiveHour {
        let reset_in = passive_reset_ep
            .map(|r| (r - now_ep).max(0))
            .unwrap_or(PASSIVE_SYNTH_RESET_SECS);
        if reset_in == 0 {
            return QuotaEta::Insufficient {
                reason: "reset_passed",
                elapsed_mins: None,
            };
        }
        return QuotaEta::DepletesIn {
            fast_m: 0,
            mid_m: 0,
            slow_m: Some(0),
            alert: true,
            basis_label: "passive".to_string(),
        };
    }

    let Some((raw_pct, entry_ep, reset_ep_opt)) = obs_meta else {
        return QuotaEta::Insufficient {
            reason: "no_data",
            elapsed_mins: None,
        };
    };

    // Step ①: resetAt truncation & freshness gate.
    let Some(rep) = reset_ep_opt else {
        return QuotaEta::Insufficient {
            reason: "no_reset_at",
            elapsed_mins: None,
        };
    };
    if rep <= 0 {
        return if k_run == 0 {
            QuotaEta::Idle
        } else {
            QuotaEta::Insufficient {
                reason: "not_started",
                elapsed_mins: Some(0),
            }
        };
    }
    if now_ep >= rep + RESET_AT_BUFFER_SECS {
        return QuotaEta::Insufficient {
            reason: "reset_passed",
            elapsed_mins: None,
        };
    }
    if now_ep >= rep {
        return QuotaEta::SafeBeforeReset {
            basis_label: "window".to_string(),
        };
    }
    let reset_in_secs = (rep - now_ep).max(0);
    if entry_ep <= 0 {
        return QuotaEta::Insufficient {
            reason: "no_data",
            elapsed_mins: None,
        };
    }
    let age_secs = (now_ep - entry_ep).max(0);
    let max_stale = match window {
        QuotaWindow::FiveHour => FIVE_HOUR_STALE_SECS,
        QuotaWindow::Weekly => ETA_WEEKLY_STALE_SECS,
    };
    if age_secs > max_stale {
        return QuotaEta::Insufficient {
            reason: "stale",
            elapsed_mins: None,
        };
    }

    // Already at 0% before reset.
    if raw_pct <= 0.0 {
        if k_run == 0 && !is_selected_for_pool {
            return QuotaEta::Idle;
        }
        return QuotaEta::DepletesIn {
            fast_m: 0,
            mid_m: 0,
            slow_m: Some(0),
            alert: k_run > 0 || is_selected_for_pool,
            basis_label: "window".to_string(),
        };
    }

    let window_secs = match window {
        QuotaWindow::FiveHour => FIVE_HOUR_WINDOW_SECS,
        QuotaWindow::Weekly => WEEKLY_WINDOW_SECS,
    };
    let t_start = rep - window_secs;
    let elapsed_obs_secs = (entry_ep - t_start).max(0);
    let elapsed_wall_mins = ((now_ep - t_start).max(0) / 60) as u64;

    // Step ②: Same-cycle history & insufficient-data gate.
    match window {
        QuotaWindow::FiveHour => {
            if elapsed_obs_secs < 25 * 60 {
                return QuotaEta::Insufficient {
                    reason: "too_early",
                    elapsed_mins: Some(elapsed_wall_mins),
                };
            }
        }
        QuotaWindow::Weekly => {
            if elapsed_obs_secs < 12 * 3600 && raw_pct > 35.0 {
                return QuotaEta::Insufficient {
                    reason: "too_early",
                    elapsed_mins: Some(elapsed_wall_mins),
                };
            }
        }
    }

    let mut obs: Vec<(i64, f64, Option<i64>)> = extract_pool_window_history(acct_quota, pool, window)
        .into_iter()
        .filter(|(ep, _, _)| *ep <= entry_ep)
        .collect();
    if let Some(last) = obs.last_mut() {
        if (entry_ep - last.0).abs() <= 10 {
            *last = (entry_ep, raw_pct, Some(rep));
        } else {
            obs.push((entry_ep, raw_pct, Some(rep)));
        }
    } else {
        obs.push((entry_ep, raw_pct, Some(rep)));
    }

    let mut cycle_rev: Vec<(i64, f64)> = vec![(entry_ep, raw_pct)];
    let mut next_pct = raw_pct;
    for &(ep, pct, pt_rep) in obs.iter().rev().skip(1) {
        if ep < t_start - SAME_CYCLE_TOLERANCE_SECS {
            break;
        }
        match pt_rep {
            Some(r) => {
                if r <= 0 || (r - rep).abs() > SAME_CYCLE_TOLERANCE_SECS {
                    break;
                }
            }
            None => {
                if ep < t_start || pct < next_pct - 1.5 {
                    break;
                }
            }
        }
        cycle_rev.push((ep, pct));
        next_pct = pct;
    }
    cycle_rev.reverse();

    let recent_step_drop = if cycle_rev.len() >= 2 {
        Some(cycle_rev[cycle_rev.len() - 2].1 - raw_pct)
    } else {
        Some((100.0 - raw_pct).max(0.0))
    };

    if cycle_rev.is_empty() || t_start < cycle_rev[0].0 {
        cycle_rev.insert(0, (t_start, 100.0));
    }

    // Step ③: Idle gate (respects multi-machine remote drop when local k_run == 0).
    let no_recent_drop = recent_step_drop.is_none_or(|d| d <= 0.0);
    if k_run == 0 && (no_recent_drop || age_secs >= 20 * 60 || !is_selected_for_pool) {
        return QuotaEta::Idle;
    }

    // Step ④: Recent-window slope + uncertainty interval [T_fast, T_slow].
    let (anc_dt, anc_pct, basis_label) = match window {
        QuotaWindow::FiveHour => {
            let best = cycle_rev
                .iter()
                .filter_map(|&(ep, pct)| {
                    let dt = entry_ep - ep;
                    (20 * 60..=60 * 60)
                        .contains(&dt)
                        .then_some(((dt - 30 * 60).abs(), dt, pct))
                })
                .min_by_key(|(dist, _, _)| *dist)
                .or_else(|| {
                    cycle_rev
                        .iter()
                        .filter_map(|&(ep, pct)| {
                            let dt = entry_ep - ep;
                            (dt >= 20 * 60).then_some((dt, dt, pct))
                        })
                        .min_by_key(|(dt, _, _)| *dt)
                });
            let Some((_, dt, pct)) = best else {
                return QuotaEta::Insufficient {
                    reason: "too_early",
                    elapsed_mins: Some(elapsed_wall_mins),
                };
            };
            let lbl = if dt <= 45 * 60 {
                "30m"
            } else if dt <= 90 * 60 {
                "1h"
            } else {
                "window"
            };
            (dt, pct, lbl.to_string())
        }
        QuotaWindow::Weekly => {
            let best = cycle_rev
                .iter()
                .filter_map(|&(ep, pct)| {
                    let dt = entry_ep - ep;
                    (dt >= 6 * 3600).then_some(((dt - 24 * 3600).abs(), dt, pct))
                })
                .min_by_key(|(dist, _, _)| *dist)
                .or_else(|| {
                    cycle_rev
                        .iter()
                        .filter_map(|&(ep, pct)| {
                            let dt = entry_ep - ep;
                            (dt >= 30 * 60).then_some((dt, dt, pct))
                        })
                        .max_by_key(|(dt, _, _)| *dt)
                });
            let Some((_, dt, pct)) = best else {
                return QuotaEta::Insufficient {
                    reason: "too_early",
                    elapsed_mins: Some(elapsed_wall_mins),
                };
            };
            let lbl = if dt >= 18 * 3600 { "24h" } else { "window" };
            (dt, pct, lbl.to_string())
        }
    };

    let drop = (anc_pct - raw_pct).max(0.0);
    if window == QuotaWindow::Weekly && drop < 3.0 {
        return QuotaEta::SafeBeforeReset { basis_label };
    }
    let dt_h = (anc_dt as f64 / 3600.0).max(1.0 / 60.0);
    let r_rec = drop / dt_h;
    if r_rec <= 0.0 || !r_rec.is_finite() {
        return QuotaEta::SafeBeforeReset { basis_label };
    }

    let elapsed_h = (elapsed_obs_secs as f64 / 3600.0).max(1.0 / 60.0);
    let r_win = (100.0 - raw_pct).max(0.0) / elapsed_h;
    let age_h = age_secs as f64 / 3600.0;
    let reset_in_h = reset_in_secs as f64 / 3600.0;

    let t_mid_h = (raw_pct / r_rec - age_h).max(0.0);
    if t_mid_h >= reset_in_h {
        return QuotaEta::SafeBeforeReset { basis_label };
    }

    let eff_pct = eff_pct_override.unwrap_or(raw_pct);
    let r_fast = (r_rec + 1.0 / dt_h).max(r_win).max(r_rec);
    let t_fast_h = (eff_pct / r_fast).max(0.0).min(t_mid_h);

    let r_slow_floor = match window {
        QuotaWindow::FiveHour => 0.2,
        QuotaWindow::Weekly => 0.05,
    };
    let r_slow_rec = ((drop - 1.0).max(0.0) / dt_h).max(r_slow_floor);
    let r_slow = if r_win > 0.0 {
        r_slow_rec.min(r_win.max(r_slow_floor))
    } else {
        r_slow_rec
    };
    let t_slow_h = (raw_pct / r_slow - age_h).max(t_mid_h);

    let reset_in_mins = (reset_in_secs / 60).max(1) as u64;
    let cap_mins = reset_in_mins.saturating_sub(1);
    let mid_m = ((t_mid_h * 60.0).round().max(0.0) as u64).min(cap_mins);
    let fast_m = ((t_fast_h * 60.0).round().max(0.0) as u64).min(mid_m);
    let slow_m = if t_slow_h >= reset_in_h {
        None
    } else {
        Some(((t_slow_h * 60.0).round().max(mid_m as f64) as u64).min(cap_mins))
    };

    // Step ⑤: High-margin anti-false-alarm gate.
    let under_reset_margin = t_mid_h < 0.85 * reset_in_h;
    let under_pct_gate = match window {
        QuotaWindow::FiveHour => eff_pct <= 50.0 || (raw_pct <= 75.0 && r_rec >= 40.0),
        QuotaWindow::Weekly => raw_pct <= 40.0,
    };
    let alert = k_run > 0 && under_reset_margin && under_pct_gate;

    QuotaEta::DepletesIn {
        fast_m,
        mid_m,
        slow_m,
        alert,
        basis_label,
    }
}

/// Unified single-pool quota evaluator shared by `auto` account selection and depletion forecasting:
/// - Auto-switch reads `tier` (`Green` / `Yellow` / `Red`), `eff_five_hour_pct`, `weekly_pct`, `unknown`
///   using the unchanged 5h/7d staleness (`2h` / `24h`), `resetAt + 60s` buffer, `passive_error`, and `5% * k_write` reserve.
/// - Depletion forecasting reads `eta_five_hour` / `eta_weekly`, computed purely from same-cycle `/usage`
///   percentage history (`resetAt`-isolated), local running counts (`k_write`, `k_run`), and `12h` weekly ETA freshness.
pub fn evaluate_pool_quota(
    acct_quota: &Value,
    pool: QuotaPool,
    cfg: &AgyAutoSwitchConfig,
    running_writers: usize,
    running_all: usize,
    is_selected_for_pool: bool,
    now_ep: i64,
) -> PoolQuotaState {
    let acct_fetched_ep = acct_quota["fetchedEpoch"].as_i64().unwrap_or(0);
    let cache_age_secs = (acct_fetched_ep > 0).then(|| (now_ep - acct_fetched_ep).max(0));

    let mut raw_5h: Option<f64> = None;
    let mut weekly: Option<f64> = None;
    let mut passive_exhausted = false;
    let mut passive_reset_ep: Option<i64> = None;

    // Track full observation metadata `(pct, entry_ep, reset_ep)` for ETA (before stale/reset skip).
    let mut eta_obs_5h: Option<(f64, i64, Option<i64>)> = None;
    let mut eta_obs_7d: Option<(f64, i64, Option<i64>)> = None;

    if let Some(entries) = acct_quota["entries"].as_array() {
        for entry in entries {
            if classify_quota_pool_name(s(entry, "pool")) != Some(pool) {
                continue;
            }
            let Some(pct) = entry["remainingPct"].as_f64().filter(|v| v.is_finite()) else {
                continue;
            };
            let is_passive = s(entry, "source") == "passive_error";
            let entry_ep = entry["fetchedEpoch"]
                .as_i64()
                .filter(|&e| e > 0)
                .unwrap_or(acct_fetched_ep);
            let reset_at = s(entry, "resetAt");
            let reset_ep = (!reset_at.is_empty()).then(|| iso_epoch(reset_at)).flatten();

            if is_passive {
                let expired = match reset_ep {
                    Some(rep) => now_ep >= rep + RESET_AT_BUFFER_SECS,
                    None => entry_ep > 0 && now_ep >= entry_ep + PASSIVE_SYNTH_RESET_SECS + RESET_AT_BUFFER_SECS,
                };
                if !expired {
                    passive_exhausted = true;
                    raw_5h = Some(0.0);
                    passive_reset_ep = reset_ep.or_else(|| {
                        (entry_ep > 0).then_some(entry_ep + PASSIVE_SYNTH_RESET_SECS)
                    });
                }
                continue;
            }

            match s(entry, "window") {
                "fiveHour" if eta_obs_5h.is_none_or(|(prev, _, _)| pct < prev) => {
                    eta_obs_5h = Some((pct, entry_ep, reset_ep));
                }
                "weekly" if eta_obs_7d.is_none_or(|(prev, _, _)| pct < prev) => {
                    eta_obs_7d = Some((pct, entry_ep, reset_ep));
                }
                _ => {}
            }

            // Past resetAt (+ 60s clock-skew buffer) -> treat window as unknown (not hardcoded 100%).
            if let Some(rep) = reset_ep {
                if now_ep >= rep + RESET_AT_BUFFER_SECS {
                    continue;
                }
            }

            // Very stale non-passive data -> degrade to unknown so old numbers never trigger switches.
            if entry_ep <= 0 {
                continue;
            }
            let age = now_ep - entry_ep;
            match s(entry, "window") {
                "fiveHour" => {
                    if age > FIVE_HOUR_STALE_SECS {
                        continue;
                    }
                    raw_5h = Some(raw_5h.map_or(pct, |c| c.min(pct)));
                }
                "weekly" => {
                    if age > WEEKLY_STALE_SECS {
                        continue;
                    }
                    weekly = Some(weekly.map_or(pct, |c| c.min(pct)));
                }
                _ => {}
            }
        }
    }

    let eff_5h = raw_5h.map(|v| {
        if passive_exhausted {
            0.0
        } else {
            (v - cfg.per_run_reserve_pct * running_writers as f64).max(0.0)
        }
    });
    let unknown = !passive_exhausted && raw_5h.is_none() && weekly.is_none();

    let tier = if passive_exhausted {
        QuotaTier::Red
    } else if eff_5h.is_none_or(|v| v >= cfg.five_hour_min_pct)
        && weekly.is_none_or(|v| v >= cfg.weekly_min_pct)
    {
        QuotaTier::Green
    } else if raw_5h.is_none_or(|v| v >= YELLOW_FIVE_HOUR_MIN_PCT)
        && weekly.is_none_or(|v| v >= YELLOW_WEEKLY_MIN_PCT)
    {
        QuotaTier::Yellow
    } else {
        QuotaTier::Red
    };

    let reset_in_five_hour_secs = if passive_exhausted {
        passive_reset_ep.map(|r| (r - now_ep).max(0))
    } else {
        eta_obs_5h
            .and_then(|(_, _, rep)| rep)
            .filter(|&r| r > 0)
            .map(|r| (r - now_ep).max(0))
    };
    let reset_in_weekly_secs = eta_obs_7d
        .and_then(|(_, _, rep)| rep)
        .filter(|&r| r > 0)
        .map(|r| (r - now_ep).max(0));

    let eff_5h_for_eta = eff_5h.or_else(|| {
        eta_obs_5h.map(|(pct, _, _)| (pct - cfg.per_run_reserve_pct * running_writers as f64).max(0.0))
    });

    let eta_five_hour = compute_window_eta(
        acct_quota,
        pool,
        QuotaWindow::FiveHour,
        eta_obs_5h,
        eff_5h_for_eta,
        passive_exhausted,
        passive_reset_ep,
        running_all,
        is_selected_for_pool,
        now_ep,
    );
    let eta_weekly = compute_window_eta(
        acct_quota,
        pool,
        QuotaWindow::Weekly,
        eta_obs_7d,
        None,
        false,
        None,
        running_all,
        is_selected_for_pool,
        now_ep,
    );

    PoolQuotaState {
        tier,
        raw_five_hour_pct: raw_5h,
        eff_five_hour_pct: eff_5h,
        weekly_pct: weekly,
        observed_five_hour_pct: raw_5h.or_else(|| eta_obs_5h.map(|(p, _, _)| p)),
        observed_weekly_pct: weekly.or_else(|| eta_obs_7d.map(|(p, _, _)| p)),
        reset_in_five_hour_secs,
        reset_in_weekly_secs,
        running_writers,
        running_all,
        passive_exhausted,
        unknown,
        cache_age_secs,
        eta_five_hour,
        eta_weekly,
    }
}

/// Convenience wrapper for auto-switch tier evaluation (uses the same `PoolQuotaState`).
pub fn evaluate_slot_pool(
    acct_quota: &Value,
    pool: QuotaPool,
    cfg: &AgyAutoSwitchConfig,
    running_writers: usize,
    now_ep: i64,
) -> PoolQuotaState {
    evaluate_pool_quota(
        acct_quota,
        pool,
        cfg,
        running_writers,
        running_writers,
        true,
        now_ep,
    )
}

/// Count currently running `agy` tasks on this machine grouped by `(account_id, pool)`:
/// - `writers`: active write runs (`mode == "write"`, excluding `.waiting` and `.scouting`) — used for 5% reserve.
/// - `total`: all active `agy` runs (excluding `.waiting`) — used for ETA idle/alert gating.
///
/// Pure helper over an explicit run directory list (read-only; never mutates `.slot` files).
pub fn count_running_pool_tasks_in(
    runs: &[PathBuf],
    exclude_run: Option<&Path>,
) -> BTreeMap<(String, QuotaPool), RunningPoolCounts> {
    let mut counts: BTreeMap<(String, QuotaPool), RunningPoolCounts> = BTreeMap::new();
    for run in runs {
        if exclude_run.is_some_and(|ex| ex == run.as_path()) {
            continue;
        }
        if run.join(".waiting").exists() {
            continue;
        }
        let is_scouting = run.join(".scouting").exists();
        let meta = json(run.join("meta.json"));
        let model = s(&meta, "model");
        if !crate::agy::is_agy(model) && s(&meta, "agent") != crate::agy::BIN {
            continue;
        }
        let acct = s(&meta, "agyAccount").trim();
        if acct.is_empty() {
            continue;
        }
        if let Some(pool) = classify_model_pool(model) {
            let entry = counts.entry((acct.to_string(), pool)).or_default();
            entry.total += 1;
            if !is_scouting && s(&meta, "mode") == "write" {
                entry.writers += 1;
            }
        }
    }
    counts
}

pub fn count_running_pool_tasks(
    state_root: &Path,
    exclude_run: Option<&Path>,
) -> BTreeMap<(String, QuotaPool), RunningPoolCounts> {
    let runs = crate::launch::machine_runs(state_root);
    count_running_pool_tasks_in(&runs, exclude_run)
}

/// Count currently running `agy` write runs on this machine grouped by `(account_id, pool)`.
pub fn count_running_writers_in(
    runs: &[PathBuf],
    exclude_run: Option<&Path>,
) -> BTreeMap<(String, QuotaPool), usize> {
    count_running_pool_tasks_in(runs, exclude_run)
        .into_iter()
        .filter_map(|(k, c)| (c.writers > 0).then_some((k, c.writers)))
        .collect()
}

pub fn count_running_writers(
    state_root: &Path,
    exclude_run: Option<&Path>,
) -> BTreeMap<(String, QuotaPool), usize> {
    let runs = crate::launch::machine_runs(state_root);
    count_running_writers_in(&runs, exclude_run)
}

/// Count all currently running `agy` sessions on this machine grouped by `account_id`,
/// across ALL roles (`write`, `scout`, `review`, etc.) and ALL model pools (including unknown pools).
///
/// Pure helper over an explicit run directory list (read-only; never mutates `.slot` files).
pub fn count_running_totals_in(
    runs: &[PathBuf],
    exclude_run: Option<&Path>,
) -> BTreeMap<String, usize> {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for run in runs {
        if exclude_run.is_some_and(|ex| ex == run.as_path()) {
            continue;
        }
        if run.join(".waiting").exists() || run.join(".scouting").exists() {
            continue;
        }
        let meta = json(run.join("meta.json"));
        let review_path = run.join("review.json");
        let is_reviewing = review_path.is_file() && s(&json(&review_path), "status") == "reviewing";
        if is_reviewing {
            // During review phase the author session is idle; count the active reviewer account if agy.
            let rev_acct = s(&meta, "reviewAgyAccount").trim();
            if !rev_acct.is_empty() {
                *counts.entry(rev_acct.to_string()).or_default() += 1;
            }
            continue;
        }
        let model = s(&meta, "model");
        if !crate::agy::is_agy(model) && s(&meta, "agent") != crate::agy::BIN {
            continue;
        }
        let acct = s(&meta, "agyAccount").trim();
        if !acct.is_empty() {
            *counts.entry(acct.to_string()).or_default() += 1;
        }
    }
    counts
}

pub(super) fn aggregate_running_totals(
    running_writers: &BTreeMap<(String, QuotaPool), usize>,
) -> BTreeMap<String, usize> {
    let mut totals: BTreeMap<String, usize> = BTreeMap::new();
    for ((acct, _pool), count) in running_writers {
        if *count > 0 {
            *totals.entry(acct.clone()).or_default() += *count;
        }
    }
    totals
}

