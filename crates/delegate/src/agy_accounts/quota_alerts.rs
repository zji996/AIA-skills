use super::*;

/// Fast snapshot for `delegate snapshot --json`: never full-scans `/proc`; when local
/// `agy-accounts/accounts.json` exists, checks only recorded active run PIDs.
#[allow(dead_code)]
pub fn snapshot_json_fast() -> Value {
    snapshot_json_fast_with_usage(None)
}

pub fn snapshot_json_fast_with_usage(
    precollected_usage: Option<&crate::usage::PrecollectedUsage>,
) -> Value {
    let has_accounts = accounts_meta_path(&accounts_root()).is_file();
    let mode = if has_accounts {
        RunningAgyScanMode::KnownRunsOnly
    } else {
        RunningAgyScanMode::Skip
    };
    snapshot_json_opts(mode, precollected_usage)
}

/// Advisory-only quota depletion warning when projected depletion precedes window reset.
/// Only emitted for currently selected accounts/pools (in `auto` mode, only when all
/// available accounts in the pool are non-Green and combined capacity cannot reach the earliest reset).
#[derive(Debug, Clone, PartialEq)]
pub struct QuotaDepletionWarning {
    pub account_id: String,
    pub active: bool,
    pub auto_all_low: bool,
    pub pool_summary: String,
    pub pool: String,
    pub window: String,
    pub window_label: String,
    pub fast_minutes: u64,
    pub remaining_minutes: u64,
    pub slow_minutes: Option<u64>,
    pub reset_in_seconds: u64,
    pub remaining_pct: f64,
    pub running_count: usize,
    pub basis: String,
}

fn short_pool_label(pool: &str) -> String {
    let low = pool.to_ascii_lowercase();
    if low.contains("gemini") {
        "Gemini".to_string()
    } else if low.contains("claude") || low.contains("gpt") {
        "Claude/GPT".to_string()
    } else if pool.is_empty() {
        "额度".to_string()
    } else {
        pool.to_string()
    }
}

/// Round ETA minutes to human-honest granularity (never overly precise like `3 小时 38 分钟`):
/// - `< 1h`: nearest 5 minutes (min 5m for non-zero)
/// - `1h..6h`: nearest 15 minutes
/// - `6h..48h`: nearest 1 hour
/// - `>= 48h`: nearest 1 day
pub fn round_eta_minutes(mins: u64) -> u64 {
    if mins == 0 {
        return 0;
    }
    if mins < 60 {
        (((mins + 2) / 5) * 5).max(5)
    } else if mins < 6 * 60 {
        ((mins + 7) / 15) * 15
    } else if mins < 48 * 60 {
        ((mins + 30) / 60) * 60
    } else {
        ((mins + 720) / 1440).max(2) * 1440
    }
}

fn format_hours_half_zh(mins: u64) -> Option<String> {
    if !(60..48 * 60).contains(&mins) || !mins.is_multiple_of(30) {
        return None;
    }
    let h = mins / 60;
    if mins.is_multiple_of(60) {
        Some(format!("{h}"))
    } else {
        Some(format!("{h}.5"))
    }
}

pub fn format_minutes_zh_short(mins: u64) -> String {
    if mins < 60 {
        return format!("{mins} 分钟");
    }
    let hours = mins / 60;
    let rem_m = mins % 60;
    if hours < 48 {
        if rem_m == 0 {
            format!("{hours} 小时")
        } else {
            format!("{hours} 小时 {rem_m} 分钟")
        }
    } else {
        let days = hours / 24;
        let rem_h = hours % 24;
        if rem_h == 0 {
            format!("{days} 天")
        } else {
            format!("{days} 天 {rem_h} 小时")
        }
    }
}

/// Format an ETA interval `[fast_m, mid_m, slow_m]` capped strictly below `reset_secs`:
/// - `mid_m == 0` -> `"即将用完"`
/// - wide interval (`(slow - fast) / mid > 25%`) -> `"约 1–1.5 小时后用完"` or `"约 1.5 小时后到重置前之间用完"`
/// - narrow interval -> rounded single value `"约 1 小时 30 分钟后用完"`
pub fn format_eta_zh_phrase(
    fast_m: u64,
    mid_m: u64,
    slow_m: Option<u64>,
    reset_secs: u64,
) -> String {
    let reset_mins = (reset_secs / 60).max(1);
    if mid_m == 0 || reset_mins <= 1 {
        return "即将用完".to_string();
    }
    let max_m = reset_mins.saturating_sub(1).max(1);
    let slow_eff = slow_m.unwrap_or(reset_mins);
    let is_wide = (slow_eff.saturating_sub(fast_m)) as f64 / (mid_m as f64) > 0.25;

    if is_wide {
        let fast_r = round_eta_minutes(fast_m).max(5).min(max_m).max(1);
        let slow_r_opt = slow_m
            .map(round_eta_minutes)
            .filter(|&sr| sr < reset_mins);
        match slow_r_opt {
            None => {
                if let Some(fh) = format_hours_half_zh(fast_r) {
                    format!("约 {fh} 小时后到重置前之间用完")
                } else {
                    format!("约 {}后到重置前之间用完", format_minutes_zh_short(fast_r))
                }
            }
            Some(slow_r) if slow_r <= fast_r => {
                format!("约 {}后用完", format_minutes_zh_short(fast_r))
            }
            Some(slow_r) => {
                if fast_r < 60 && slow_r < 60 {
                    format!("约 {fast_r}–{slow_r} 分钟后用完")
                } else if let (Some(fh), Some(sh)) =
                    (format_hours_half_zh(fast_r), format_hours_half_zh(slow_r))
                {
                    format!("约 {fh}–{sh} 小时后用完")
                } else if fast_r >= 48 * 60 && slow_r >= 48 * 60 && fast_r.is_multiple_of(1440) && slow_r.is_multiple_of(1440) {
                    format!("约 {}–{} 天后用完", fast_r / 1440, slow_r / 1440)
                } else {
                    format!(
                        "约 {}–{}后用完",
                        format_minutes_zh_short(fast_r),
                        format_minutes_zh_short(slow_r)
                    )
                }
            }
        }
    } else {
        let mid_r = round_eta_minutes(mid_m).min(max_m).max(1);
        format!("约 {}后用完", format_minutes_zh_short(mid_r))
    }
}

pub fn format_reset_zh_short(secs: u64) -> String {
    let mins = secs / 60;
    if mins < 60 {
        format!("{} 分钟", mins.max(1))
    } else if mins < 48 * 60 {
        let h = mins / 60;
        let m = mins % 60;
        if m == 0 {
            format!("{h} 小时")
        } else {
            format!("{h} 小时 {m} 分钟")
        }
    } else {
        let d = (secs + 43_200) / 86_400;
        format!("{d} 天")
    }
}

pub(super) fn find_acct_pool_window_entry(
    acct: &Value,
    window_key: &str,
    pool_opt: Option<&str>,
) -> Option<(u64, f64)> {
    find_acct_pool_window_entry_meta(acct, window_key, pool_opt).map(|(rs, pct, _)| (rs, pct))
}

pub(super) fn find_acct_pool_window_entry_meta(
    acct: &Value,
    window_key: &str,
    pool_opt: Option<&str>,
) -> Option<(u64, f64, bool)> {
    let entries = acct["quota"]["entries"].as_array()?;
    let target_pool = pool_opt.and_then(classify_quota_pool_name);
    for e in entries {
        if s(e, "window") != window_key {
            continue;
        }
        if let Some(tp) = target_pool {
            if classify_quota_pool_name(s(e, "pool")) != Some(tp) {
                continue;
            }
        } else if let Some(p) = pool_opt.filter(|p| !p.is_empty()) {
            if s(e, "pool") != p {
                continue;
            }
        }
        if let Some(reset_s) = e["resetInSeconds"].as_u64() {
            if reset_s > 0 {
                let pct = e["remainingPct"].as_f64().unwrap_or(0.0);
                let is_passive = s(e, "source") == "passive_error";
                return Some((reset_s, pct, is_passive));
            }
        }
    }
    None
}

pub(super) fn acct_pool_tier(acct: &Value, pool: QuotaPool) -> Option<String> {
    if let Some(pools) = acct["quotaEstimate"]["pools"].as_array() {
        for pe in pools {
            if classify_quota_pool_name(s(pe, "pool")) == Some(pool) {
                let t = s(pe, "tier");
                if !t.is_empty() {
                    return Some(t.to_string());
                }
                for wk in ["fiveHour", "weekly"] {
                    let wt = s(&pe[wk], "tier");
                    if !wt.is_empty() {
                        return Some(wt.to_string());
                    }
                }
            }
        }
    }
    None
}

pub(super) struct ExtractedWindowAlert {
    pub(super) pool_raw: String,
    pub(super) fast_m: u64,
    pub(super) mid_m: u64,
    pub(super) slow_m: Option<u64>,
    pub(super) reset_secs: u64,
    pub(super) rem_pct: f64,
    pub(super) running_count: usize,
    pub(super) basis: String,
}

fn extract_window_alert_from_obj(
    acct: &Value,
    est_obj: &Value,
    window_key: &str,
    pool_hint: Option<&str>,
) -> Option<ExtractedWindowAlert> {
    if !est_obj.is_object() {
        return None;
    }
    if s(est_obj, "status") != "depletes" || !b(est_obj, "alert") {
        return None;
    }
    let mid_m = est_obj["midMinutes"].as_u64()?;
    let fast_m = est_obj["fastMinutes"].as_u64().unwrap_or(mid_m).min(mid_m);
    let slow_m = est_obj["slowMinutes"].as_u64();
    let pool_raw = pool_hint
        .filter(|p| !p.is_empty())
        .or_else(|| {
            let p = s(est_obj, "pool");
            (!p.is_empty()).then_some(p)
        })
        .unwrap_or("");
    let (reset_secs, rem_pct) = find_acct_pool_window_entry(acct, window_key, Some(pool_raw))
        .or_else(|| {
            let rs = est_obj["resetInSeconds"].as_u64().filter(|&s| s > 0)?;
            let pct = est_obj["remainingPct"].as_f64().unwrap_or(0.0);
            Some((rs, pct))
        })?;
    if mid_m.saturating_mul(60) >= reset_secs {
        return None;
    }
    let running_count = est_obj["runningCount"].as_u64().unwrap_or(0) as usize;
    let basis = s(est_obj, "basis").to_string();
    Some(ExtractedWindowAlert {
        pool_raw: pool_raw.to_string(),
        fast_m,
        mid_m,
        slow_m,
        reset_secs,
        rem_pct,
        running_count,
        basis,
    })
}

/// Extract quota depletion-before-reset warnings from an `agyAccounts` snapshot JSON object.
/// Only alerts on currently selected accounts & pools:
/// - Fixed mode (`mode != "auto"`): checks ONLY the active account (standby accounts never alert).
/// - `auto` mode (`mode == "auto"`): checks each pool's selected account; suppresses warning if
///   another healthy account in that pool is Green or resets before current depletion; warns only
///   when all available accounts in the pool are non-Green and combined capacity cannot reach
///   the earliest `resetAt`.
pub fn detect_quota_depletion_warnings(snap: &Value) -> Vec<QuotaDepletionWarning> {
    let mut warnings = Vec::new();
    let Some(accounts) = snap["accounts"].as_array() else {
        return warnings;
    };
    let is_auto = s(snap, "mode") == AUTO_ACCOUNT_ID || b(&snap["autoSwitch"], "enabled");
    let snap_active = s(snap, "active");

    if !is_auto {
        for acct in accounts {
            let id = s(acct, "id").to_string();
            if id.is_empty() {
                continue;
            }
            let active = b(acct, "active") || (!snap_active.is_empty() && id == snap_active);
            if !active {
                continue;
            }
            let quota = &acct["quota"];
            if !b(quota, "ok") || b(quota, "identityMismatch") {
                continue;
            }
            let qest = &acct["quotaEstimate"];
            if !qest.is_object() {
                continue;
            }
            let mut seen: std::collections::HashSet<(String, String)> =
                std::collections::HashSet::new();
            let mut push_win = |est_obj: &Value, window_key: &str, pool_hint: Option<&str>| {
                let Some(ExtractedWindowAlert {
                    pool_raw,
                    fast_m,
                    mid_m,
                    slow_m,
                    reset_secs,
                    rem_pct,
                    running_count,
                    basis,
                }) = extract_window_alert_from_obj(acct, est_obj, window_key, pool_hint)
                else {
                    return;
                };
                let pool_disp = short_pool_label(&pool_raw);
                if !seen.insert((pool_disp.clone(), window_key.to_string())) {
                    return;
                }
                let window_label = match window_key {
                    "fiveHour" => "5 小时".to_string(),
                    _ => "本周".to_string(),
                };
                warnings.push(QuotaDepletionWarning {
                    account_id: id.clone(),
                    active: true,
                    auto_all_low: false,
                    pool_summary: String::new(),
                    pool: pool_disp,
                    window: window_key.to_string(),
                    window_label,
                    fast_minutes: fast_m,
                    remaining_minutes: mid_m,
                    slow_minutes: slow_m,
                    reset_in_seconds: reset_secs,
                    remaining_pct: rem_pct,
                    running_count,
                    basis,
                });
            };
            if let Some(pools) = qest["pools"].as_array() {
                for pe in pools {
                    let pname = s(pe, "pool");
                    push_win(&pe["fiveHour"], "fiveHour", Some(pname));
                    push_win(&pe["weekly"], "weekly", Some(pname));
                }
            }
            push_win(&qest["fiveHour"], "fiveHour", None);
            push_win(&qest["weekly"], "weekly", None);
        }
    } else {
        // `auto` mode: evaluate per pool.
        let healthy_accts: Vec<&Value> = accounts
            .iter()
            .filter(|a| {
                !s(a, "id").is_empty()
                    && b(&a["quota"], "ok")
                    && !b(&a["quota"], "identityMismatch")
            })
            .collect();

        for pool in QuotaPool::ALL {
            let pkey = pool.key();
            let sel_id = {
                let ps = s(&snap["autoSwitch"]["poolSummary"][pkey], "selected");
                if !ps.is_empty() {
                    ps.to_string()
                } else {
                    let pc = s(&snap["autoSwitch"]["poolCurrent"], pkey);
                    if !pc.is_empty() {
                        pc.to_string()
                    } else {
                        snap_active.to_string()
                    }
                }
            };
            let Some(sel_acct) = healthy_accts
                .iter()
                .copied()
                .find(|a| s(a, "id") == sel_id)
                .or_else(|| healthy_accts.first().copied())
            else {
                continue;
            };
            let sel_acct_id = s(sel_acct, "id").to_string();

            for window_key in ["fiveHour", "weekly"] {
                // Find the selected account's estimate for this (pool, window).
                let est_obj = sel_acct["quotaEstimate"]["pools"]
                    .as_array()
                    .and_then(|arr| {
                        arr.iter()
                            .find(|pe| classify_quota_pool_name(s(pe, "pool")) == Some(pool))
                            .map(|pe| &pe[window_key])
                    })
                    .unwrap_or(&Value::Null);
                let Some(ExtractedWindowAlert {
                    fast_m,
                    mid_m,
                    slow_m,
                    reset_secs: cur_reset_secs,
                    rem_pct: cur_pct,
                    running_count,
                    basis,
                    ..
                }) = extract_window_alert_from_obj(
                    sel_acct,
                    est_obj,
                    window_key,
                    Some(pool.label()),
                )
                else {
                    continue;
                };

                // Suppress if ANY other healthy account in this pool is Green or resets before current depletion
                // (ignoring synthetic `passive_error` resets and accounts whose weekly pool is already Red).
                let other_can_takeover = healthy_accts.iter().any(|other| {
                    if s(other, "id") == sel_acct_id {
                        return false;
                    }
                    if acct_pool_tier(other, pool).as_deref() == Some("green") {
                        return true;
                    }
                    if let Some((other_reset_s, _, is_passive)) =
                        find_acct_pool_window_entry_meta(other, window_key, Some(pool.label()))
                    {
                        let weekly_blocked = window_key == "fiveHour"
                            && find_acct_pool_window_entry(other, "weekly", Some(pool.label()))
                                .is_some_and(|(_, wpct)| wpct < YELLOW_WEEKLY_MIN_PCT);
                        if !is_passive && !weekly_blocked && other_reset_s <= mid_m.saturating_mul(60) {
                            return true;
                        }
                    }
                    false
                });
                if other_can_takeover {
                    continue;
                }

                // All accounts in this pool are non-Green (or single account): check combined capacity vs earliest reset.
                let mut earliest_reset = cur_reset_secs;
                let mut combined_pct = cur_pct.max(0.0);
                let mut parts: Vec<String> = Vec::new();
                let win_short = if window_key == "fiveHour" { "5h" } else { "周" };
                for a in &healthy_accts {
                    let aid = s(a, "id");
                    if let Some((rs, pct, is_passive)) =
                        find_acct_pool_window_entry_meta(a, window_key, Some(pool.label()))
                    {
                        let weekly_blocked = window_key == "fiveHour"
                            && find_acct_pool_window_entry(a, "weekly", Some(pool.label()))
                                .is_some_and(|(_, wpct)| wpct < YELLOW_WEEKLY_MIN_PCT);
                        if !is_passive && !weekly_blocked && rs > 0 && rs < earliest_reset {
                            earliest_reset = rs;
                        }
                        if aid != sel_acct_id && !weekly_blocked && !is_passive {
                            combined_pct += pct.max(0.0);
                        }
                        parts.push(format!("{aid} {win_short} {:.0}%", pct));
                    }
                }
                let scale = if cur_pct > 0.5 {
                    (combined_pct / cur_pct).max(1.0)
                } else {
                    1.0
                };
                let combined_mid_m = ((mid_m as f64) * scale).round() as u64;
                if combined_mid_m.saturating_mul(60) >= earliest_reset {
                    continue;
                }
                let combined_fast_m = ((fast_m as f64) * scale).round() as u64;
                let combined_slow_m = slow_m
                    .map(|sm| ((sm as f64) * scale).round() as u64)
                    .filter(|&sm| sm.saturating_mul(60) < earliest_reset);

                let window_label = match window_key {
                    "fiveHour" => "5 小时".to_string(),
                    _ => "本周".to_string(),
                };
                warnings.push(QuotaDepletionWarning {
                    account_id: sel_acct_id.clone(),
                    active: true,
                    auto_all_low: healthy_accts.len() > 1,
                    pool_summary: parts.join(" / "),
                    pool: pool.short_label().to_string(),
                    window: window_key.to_string(),
                    window_label,
                    fast_minutes: combined_fast_m.min(combined_mid_m),
                    remaining_minutes: combined_mid_m,
                    slow_minutes: combined_slow_m,
                    reset_in_seconds: earliest_reset,
                    remaining_pct: cur_pct,
                    running_count,
                    basis,
                });
            }
        }
    }

    warnings.sort_by(|a, b| {
        b.active
            .cmp(&a.active)
            .then_with(|| a.remaining_minutes.cmp(&b.remaining_minutes))
            .then_with(|| a.account_id.cmp(&b.account_id))
    });
    warnings
}

fn eta_window_priority(est: &Value) -> (u8, u64) {
    match s(est, "status") {
        "depletes" if b(est, "alert") => (0, est["midMinutes"].as_u64().unwrap_or(u64::MAX)),
        "depletes" => (1, est["midMinutes"].as_u64().unwrap_or(u64::MAX)),
        "insufficient" if s(est, "reason") == "too_early" => (2, 0),
        "safe" => (
            3,
            (est["remainingPct"].as_f64().unwrap_or(100.0) * 100.0).round() as u64,
        ),
        "idle" => (
            4,
            (est["remainingPct"].as_f64().unwrap_or(100.0) * 100.0).round() as u64,
        ),
        _ => (5, 0),
    }
}

fn build_account_quota_estimate_json(
    acct_quota: &Value,
    cfg: &AgyAutoSwitchConfig,
    running_tasks: &BTreeMap<(String, QuotaPool), RunningPoolCounts>,
    acct_id: &str,
    selected_by_pool: &BTreeMap<QuotaPool, String>,
    now_ep: i64,
) -> Value {
    if !b(acct_quota, "ok") || b(acct_quota, "identityMismatch") {
        return Value::Null;
    }
    let mut pool_names: Vec<(String, QuotaPool)> = Vec::new();
    if let Some(arr) = acct_quota["entries"].as_array() {
        for e in arr {
            let pname = s(e, "pool");
            if pname.is_empty() {
                continue;
            }
            if let Some(pool) = classify_quota_pool_name(pname) {
                if !pool_names.iter().any(|(_, p)| *p == pool) {
                    pool_names.push((pname.to_string(), pool));
                }
            }
        }
    }
    if pool_names.is_empty() {
        return Value::Null;
    }

    let mut pool_estimates: Vec<Value> = Vec::new();
    let mut best_five_hour: Option<((u8, u64), Value)> = None;
    let mut best_weekly: Option<((u8, u64), Value)> = None;

    for (pname, pool) in &pool_names {
        let counts = running_tasks
            .get(&(acct_id.to_string(), *pool))
            .copied()
            .unwrap_or_default();
        let is_selected = selected_by_pool
            .get(pool)
            .is_some_and(|sid| sid == acct_id);
        let st = evaluate_pool_quota(
            acct_quota,
            *pool,
            cfg,
            counts.writers,
            counts.total,
            is_selected,
            now_ep,
        );
        let pfh = st.window_eta_json(pname, "fiveHour");
        let pw = st.window_eta_json(pname, "weekly");
        if let Some(ref fhv) = pfh {
            let prio = eta_window_priority(fhv);
            if best_five_hour.as_ref().is_none_or(|(bp, _)| prio < *bp) {
                best_five_hour = Some((prio, fhv.clone()));
            }
        }
        if let Some(ref wv) = pw {
            let prio = eta_window_priority(wv);
            if best_weekly.as_ref().is_none_or(|(bp, _)| prio < *bp) {
                best_weekly = Some((prio, wv.clone()));
            }
        }
        if pfh.is_some() || pw.is_some() {
            let mut pe = json!({
                "pool": pname,
                "tier": st.tier.as_str(),
            });
            if let Some(fh) = pfh {
                pe["fiveHour"] = fh;
            }
            if let Some(w) = pw {
                pe["weekly"] = w;
            }
            pool_estimates.push(pe);
        }
    }

    if best_five_hour.is_none() && best_weekly.is_none() && pool_estimates.is_empty() {
        return Value::Null;
    }
    let mut obj = Map::new();
    if let Some((_, fh)) = best_five_hour {
        obj.insert("fiveHour".into(), fh);
    }
    if let Some((_, w)) = best_weekly {
        obj.insert("weekly".into(), w);
    }
    if !pool_estimates.is_empty() {
        obj.insert("pools".into(), Value::Array(pool_estimates));
    }
    Value::Object(obj)
}

/// Build a lightweight lock-free accounts/quota snapshot for advisory alerts in `state`
/// without scanning `/proc` (isolated-state safe for unit/integration tests).
pub fn quota_snapshot_for_alerts_in(state: &Path, now_ep: i64) -> Option<Value> {
    let qpath = state.join("agy-quota.json");
    let root = accounts_root();
    let use_real_accounts = state == state_dir() && accounts_meta_path(&root).is_file();
    if use_real_accounts {
        return Some(snapshot_json_opts(RunningAgyScanMode::Skip, None));
    }
    if !qpath.is_file() {
        return None;
    }
    let quota_cache = json(&qpath);
    if !quota_cache.is_object() {
        return None;
    }
    // Isolated state dir (e.g. unit/integration tests): build synthetic snapshot purely from `state`.
    let mut acct_ids: Vec<String> = Vec::new();
    let mut active_id = String::new();
    if let Some(accts) = quota_cache["accounts"].as_object() {
        for (id, v) in accts {
            if b(v, "active") && active_id.is_empty() {
                active_id = id.clone();
            }
            acct_ids.push(id.clone());
        }
    }
    if acct_ids.is_empty() {
        return None;
    }
    acct_ids.sort();
    if active_id.is_empty() {
        active_id = acct_ids[0].clone();
    }
    let cfg = AgyAutoSwitchConfig::default();
    let running_tasks = count_running_pool_tasks(state, None);
    let mut selected_by_pool = BTreeMap::new();
    for pool in QuotaPool::ALL {
        selected_by_pool.insert(pool, active_id.clone());
    }
    let mut items = Vec::new();
    for id in &acct_ids {
        let mut item = json!({
            "id": id,
            "active": id == &active_id,
        });
        if let Some(q) = enrich_quota_for_snapshot(&quota_cache["accounts"][id], now_ep) {
            item["quota"] = q;
        }
        let qest = build_account_quota_estimate_json(
            &quota_cache["accounts"][id],
            &cfg,
            &running_tasks,
            id,
            &selected_by_pool,
            now_ep,
        );
        if !qest.is_null() {
            item["quotaEstimate"] = qest;
        }
        items.push(item);
    }
    let mut snap = json!({ "active": active_id, "mode": "fixed", "accounts": items });
    let rate_shifts = crate::quota_rate::load_cached_shifts_in(state, now_ep);
    if !rate_shifts.is_empty() {
        snap["rateShifts"] = Value::Array(rate_shifts);
    }
    Some(snap)
}


/// Format a prominent single-line warning for `delegate status` (advisory only).
pub fn format_status_quota_warning_line(warnings: &[QuotaDepletionWarning]) -> Option<String> {
    let top = warnings.first()?;
    let eta = format_eta_zh_phrase(
        top.fast_minutes,
        top.remaining_minutes,
        top.slow_minutes,
        top.reset_in_seconds,
    );
    let reset = format_reset_zh_short(top.reset_in_seconds);
    let extra = if warnings.len() > 1 {
        format!("；另有 {} 项也预计提前用完", warnings.len() - 1)
    } else {
        String::new()
    };
    if top.auto_all_low && !top.pool_summary.is_empty() {
        Some(format!(
            "⚠ 额度预警：auto 模式 {} 池所有可用号均偏低（{}），{}额度{}（最早 {}后重置）{extra}",
            top.pool, top.pool_summary, top.window_label, eta, reset
        ))
    } else {
        let role = if top.active { "当前账号 " } else { "账号 " };
        Some(format!(
            "⚠ 额度预警：{role}{} 的 {} {}额度{}（{}后重置；可手动切号或启用 auto）{extra}",
            top.account_id, top.pool, top.window_label, eta, reset
        ))
    }
}

pub(super) fn format_cli_quota_estimate_line(label: &str, est: &Value) -> Option<String> {
    if !est.is_object() {
        return None;
    }
    let pool = short_pool_label(s(est, "pool"));
    let basis = s(est, "basis");
    let running = est["runningCount"].as_u64().unwrap_or(0);
    let run_note = if running > 0 {
        format!(", running {running}")
    } else {
        String::new()
    };
    let status = s(est, "status");
    let detail = match status {
        "depletes" => {
            let mid_m = est["midMinutes"].as_u64().unwrap_or(0);
            let fast_m = est["fastMinutes"].as_u64().unwrap_or(mid_m);
            let slow_m = est["slowMinutes"].as_u64();
            let reset_s = est["resetInSeconds"].as_u64().unwrap_or(u64::MAX);
            let phrase = format_eta_zh_phrase(fast_m, mid_m, slow_m, reset_s);
            let basis_note = if basis.is_empty() {
                String::new()
            } else {
                format!("basis {basis}{run_note}")
            };
            if basis_note.is_empty() {
                phrase
            } else {
                format!("{phrase} ({basis_note})")
            }
        }
        "safe" => {
            if basis.is_empty() {
                "重置前够用".to_string()
            } else {
                format!("重置前够用 (basis {basis}{run_note})")
            }
        }
        "idle" => "空闲（无在跑任务）".to_string(),
        "insufficient" => {
            let reason = s(est, "reason");
            match reason {
                "too_early" => {
                    let em = est["elapsedMinutes"].as_u64().unwrap_or(0);
                    let pct = est["remainingPct"].as_f64().unwrap_or(100.0);
                    format!(
                        "刚重置 {}（剩 {pct:.0}%），数据不足暂不外推",
                        format_minutes_zh_short(em)
                    )
                }
                "not_started" => "尚未使用（剩 100%），暂不外推".to_string(),
                "stale" => "缓存已过期，暂不外推".to_string(),
                "reset_passed" => "已过重置时间，待下次刷新".to_string(),
                _ => "数据不足，暂不外推".to_string(),
            }
        }
        _ => return None,
    };
    Some(format!("  {label} estimate ({pool}): {detail}"))
}

pub(super) fn snapshot_json_opts(
    scan_mode: RunningAgyScanMode,
    precollected_usage: Option<&crate::usage::PrecollectedUsage>,
) -> Value {
    let root = accounts_root();
    let home_dir = home();
    let state_root = state_dir();
    let state = load_state(&root);
    let active_id = state["active"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let live = live_email(&home_dir).unwrap_or_default();
    let running = match scan_mode {
        RunningAgyScanMode::FullProc => detect_running_agy_for_home(&home_dir),
        RunningAgyScanMode::KnownRunsOnly => detect_running_agy_from_known_runs(&state_root),
        RunningAgyScanMode::Skip => Vec::new(),
    };

    let now_ep = epoch() as i64;
    let quota_cache = load_quota_cache();
    let empty_map = Map::new();
    let accounts_map = state["accounts"].as_object().unwrap_or(&empty_map);
    let usage_snap = if !accounts_map.is_empty() || crate::usage::ledger_path().is_file() {
        Some(match precollected_usage {
            Some(pre) => crate::usage::accounts_usage_snapshot_from_precollected(accounts_map, pre),
            None => crate::usage::accounts_usage_snapshot(accounts_map),
        })
    } else {
        None
    };

    let auto_cfg = load_agy_auto_switch_config();
    let auto_mode = is_auto_mode_state(&state);
    let pool_cur = load_pool_current_in(&state_root);
    let active_runs = crate::launch::machine_runs(&state_root);
    let running_tasks = count_running_pool_tasks_in(&active_runs, None);
    let running_totals = count_running_totals_in(&active_runs, None);
    let running_writers: BTreeMap<(String, QuotaPool), usize> = running_tasks
        .iter()
        .filter_map(|(k, c)| (c.writers > 0).then_some((k.clone(), c.writers)))
        .collect();

    let mut pool_cur_json = Map::new();
    let mut pool_summary_json = Map::new();
    let mut selected_by_pool: BTreeMap<QuotaPool, String> = BTreeMap::new();
    let mut auto_eval_state = state.clone();
    auto_eval_state["mode"] = json!(AUTO_ACCOUNT_ID);
    for pool in QuotaPool::ALL {
        let cur = pool_cur
            .get(&pool)
            .filter(|id| state["accounts"].get(id.as_str()).is_some())
            .cloned()
            .or_else(|| active_id.clone());
        if let Some(id) = cur {
            pool_cur_json.insert(pool.key().to_string(), json!(id));
        }
        let probe_model = match pool {
            QuotaPool::Gemini => "agy/gemini",
            QuotaPool::ClaudeGpt => "agy/claude",
        };
        let dec = select_account_for_new_session_with_totals_in(
            &root,
            &auto_eval_state,
            &quota_cache,
            &pool_cur,
            &running_writers,
            &running_totals,
            probe_model,
            "",
            false,
            &auto_cfg,
            now_ep,
        );
        let cur_id = dec.current_before.clone().unwrap_or_default();
        let sel_id = dec.selected_id.clone().unwrap_or_default();
        let effective_sel = if auto_mode {
            (!sel_id.is_empty()).then_some(sel_id.clone()).or_else(|| active_id.clone())
        } else {
            active_id.clone()
        };
        if let Some(sid) = effective_sel {
            selected_by_pool.insert(pool, sid);
        }
        let sel_eval = if !sel_id.is_empty() {
            let counts = running_tasks
                .get(&(sel_id.clone(), pool))
                .copied()
                .unwrap_or_default();
            Some(evaluate_pool_quota(
                &quota_cache["accounts"][&sel_id],
                pool,
                &auto_cfg,
                counts.writers,
                counts.total,
                true,
                now_ep,
            ))
        } else {
            None
        };
        pool_summary_json.insert(
            pool.key().to_string(),
            json!({
                "pool": pool.key(),
                "label": pool.short_label(),
                "current": cur_id,
                "selected": sel_id,
                "tier": sel_eval.as_ref().map(|e| e.tier.as_str()).unwrap_or("green"),
                "tierLabel": sel_eval.as_ref().map(|e| e.tier.label_zh()).unwrap_or("绿"),
                "wouldSwitch": dec.switched.is_some(),
                "reason": dec.reason,
            }),
        );
    }

    let mut items: Vec<Value> = Vec::new();
    if let Some(map) = state["accounts"].as_object() {
        let mut keys: Vec<&String> = map.keys().collect();
        keys.sort();
        for id in keys {
            let entry = &map[id];
            let sdir = slot_dir(&root, id);
            let email = {
                let stored = s(entry, "email");
                if !stored.is_empty() {
                    stored.to_string()
                } else {
                    slot_email(&sdir).unwrap_or_default()
                }
            };
            let is_active = active_id.as_deref() == Some(id.as_str());
            let files = slot_present_files(&sdir);
            let token_expiry = slot_token_expiry(&sdir).unwrap_or_default();
            let usage_view = usage_snap.as_ref().and_then(|u| u.per_account.get(id));
            let stored_last_used = s(entry, "lastUsedAt");
            let effective_last_used = match usage_view.and_then(|v| v.last_used_at.as_deref()) {
                Some(u_ts) if !u_ts.is_empty() && (stored_last_used.is_empty() || u_ts > stored_last_used) => {
                    u_ts.to_string()
                }
                _ => stored_last_used.to_string(),
            };
            let mut item = json!({
                "id": id,
                "email": email,
                "label": s(entry, "label"),
                "active": is_active,
                "addedAt": s(entry, "addedAt"),
                "lastUsedAt": effective_last_used,
                "lastSyncedAt": s(entry, "lastSyncedAt"),
                "tokenExpiresAt": token_expiry,
                "files": files,
                "fileCount": files.len(),
                "source": s(entry, "source"),
            });
            if let Some(mut q) = enrich_quota_for_snapshot(&quota_cache["accounts"][id], now_ep) {
                if q["authFailedEpoch"].as_i64().unwrap_or(0) > 0
                    && !slot_is_auth_failed(&sdir, &quota_cache["accounts"][id])
                {
                    if let Some(obj) = q.as_object_mut() {
                        obj.remove("authFailedEpoch");
                        obj.remove("authFailedAt");
                    }
                }
                item["quota"] = q;
            }
            if let Some(mc) = build_model_catalog_summary_json(&quota_cache["accounts"][id], now_ep) {
                item["modelCatalog"] = mc;
            }
            if let Some(view) = usage_view {
                item["usage"] = view.usage.clone();
                if !view.quota_note.is_null() {
                    item["quotaNote"] = view.quota_note.clone();
                }
            }
            let qest = build_account_quota_estimate_json(
                &quota_cache["accounts"][id],
                &auto_cfg,
                &running_tasks,
                id,
                &selected_by_pool,
                now_ep,
            );
            if !qest.is_null() {
                item["quotaEstimate"] = qest;
            }
            items.push(item);
        }
    }

    let dup_groups = find_duplicate_quota_slot_groups(&items);

    let live_slot_id = find_slot_by_email(&state, &live);
    let pending_host_login = effective_pending_host_login(&root, live_slot_id.as_deref());
    let live_email_masked = if live.is_empty() {
        String::new()
    } else {
        mask_email(&live)
    };
    // Delegation selection and local ~/.gemini login are decoupled; differing is normal, not drift.
    let live_drifted = false;

    let running_json: Vec<Value> = running.iter().map(running_agy_to_json).collect();

    let quota_updated_at = s(&quota_cache, "updatedAt").to_string();
    let quota_updated_ep = quota_cache["updatedEpoch"].as_i64().unwrap_or(0);
    let quota_age_secs = if quota_updated_ep > 0 {
        Some((now_ep - quota_updated_ep).max(0))
    } else {
        None
    };

    let mut auto_switch_json = auto_cfg.to_json();
    auto_switch_json["enabled"] = json!(auto_mode);
    auto_switch_json["mode"] = json!(if auto_mode { "auto" } else { "fixed" });
    auto_switch_json["loadBalanceFiveHourGapPct"] = json!(LOAD_BALANCE_FIVE_HOUR_GAP_PCT);
    auto_switch_json["poolCurrent"] = Value::Object(pool_cur_json);
    auto_switch_json["poolSummary"] = Value::Object(pool_summary_json);
    let selected_str: Option<String> = if auto_mode {
        Some(AUTO_ACCOUNT_ID.to_string())
    } else {
        active_id.clone()
    };

    let mut out = json!({
        "root": root.to_string_lossy(),
        "active": active_id,
        "mode": if auto_mode { "auto" } else { "fixed" },
        "selected": selected_str,
        "liveSlot": live_slot_id,
        "pendingHostLogin": pending_host_login,
        "liveEmail": live,
        "liveEmailMasked": live_email_masked,
        "liveDrifted": live_drifted,
        "runningAgy": running_json,
        "accounts": items,
        "quotaUpdatedAt": quota_updated_at,
        "quotaAgeSeconds": quota_age_secs,
        "autoSwitch": auto_switch_json,
    });
    if !dup_groups.is_empty() {
        out["duplicateQuotaGroups"] = json!(dup_groups);
    }
    if let Some(snap) = usage_snap {
        out["unassignedUsage"] = snap.unassigned;
    }
    let rate_shifts = crate::quota_rate::load_cached_shifts_in(&state_dir(), now_ep);
    if !rate_shifts.is_empty() {
        out["rateShifts"] = Value::Array(rate_shifts);
    }
    out
}

