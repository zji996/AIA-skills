use super::*;

/// Recorded account switch (`auto`, `handoff`, `model_missing`, or `fallback`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyAccountSwitch {
    pub kind: String,
    pub from: String,
    pub to: String,
    pub model: Option<String>,
    pub reason: String,
    pub pool: Option<String>,
    pub from_quota: Option<Value>,
    pub to_quota: Option<Value>,
    pub cache_age_secs: Option<i64>,
}

/// Result of resolving an `agy` account slot and preparing its credential overlay.
pub struct PreparedAgyAccount {
    pub account_id: Option<String>,
    pub overlay: Option<AgyCredOverlay>,
    pub switched: Option<AgyAccountSwitch>,
}

#[derive(Debug, Clone)]
pub struct AutoSwitchDecision {
    pub selected_id: Option<String>,
    pub current_before: Option<String>,
    pub pool: Option<QuotaPool>,
    pub pointer_changed: bool,
    pub switched: Option<AgyAccountSwitch>,
    pub reason: String,
}

fn red_tiebreak_key(eval: &PoolQuotaState) -> (bool, i64) {
    if eval.passive_exhausted {
        return (false, 0);
    }
    let five_pos = eval.raw_five_hour_pct.unwrap_or(0.0) > 0.0;
    let min_pct = match (eval.raw_five_hour_pct, eval.weekly_pct) {
        (Some(f), Some(w)) => f.min(w),
        (Some(f), None) => f,
        (None, Some(w)) => w,
        (None, None) => 0.0,
    };
    (five_pos, (min_pct * 100.0).round() as i64)
}

fn slot_has_any_zero_entry(acct_quota: &Value, now_ep: i64) -> bool {
    let acct_fetched_ep = acct_quota["fetchedEpoch"].as_i64().unwrap_or(0);
    for entry in acct_quota["entries"].as_array().into_iter().flatten() {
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
                return true;
            }
            continue;
        }
        if let Some(rep) = reset_ep {
            if now_ep >= rep + RESET_AT_BUFFER_SECS {
                continue;
            }
        }
        if entry_ep <= 0 {
            continue;
        }
        let age = now_ep - entry_ep;
        let stale = match s(entry, "window") {
            "fiveHour" => age > FIVE_HOUR_STALE_SECS,
            "weekly" => age > WEEKLY_STALE_SECS,
            _ => age > WEEKLY_STALE_SECS,
        };
        if !stale && pct <= 0.0 {
            return true;
        }
    }
    false
}

/// Pure three-level concurrency + quota load-balancing selector for a new `agy` session.
///
/// Rules:
/// - If not in `auto` mode or `<= 1` configured account: returns `active_id` with zero switches.
/// - Filters out unhealthy slots (deleted, missing creds, `identityMismatch`, `authFailed`) and
///   catalog-excluded slots (when `check_catalog` is true).
/// - Known model pool (`Gemini` / `ClaudeGpt`):
///   - Starts from `poolCurrent[pool]` (defaulting to `active_id`).
///   - Evaluates tiers: Green (`eff_5h >= fiveHourMinPct && 7d >= weeklyMinPct`, or unknown) >
///     Yellow (`5h >= 5% && 7d >= 2%`, no passive_error) > Red (rest).
///   - Level 1 (tier upgrade): if any healthy candidate has STRICTLY higher tier (`tier(other) > tier(cur)`),
///     picks best by `(tier DESC, running_total ASC, !unknown DESC, eff_5h DESC, 7d DESC, id ASC)`.
///   - Level 2 (same-tier concurrency spread, zero hysteresis): when `cur.tier >= Yellow` and any
///     same-tier healthy candidate has `other_running < cur_running`, switches to lowest concurrency
///     by `(running_total ASC, !unknown DESC, eff_5h DESC, 7d DESC, id ASC)`.
///   - Level 3 (same-tier same-concurrency quota balance, 15% hysteresis): when `cur.tier == Green`
///     (non-unknown) and any same-tier same-concurrency non-unknown candidate satisfies
///     `other.eff_5h >= cur.eff_5h + LOAD_BALANCE_FIVE_HOUR_GAP_PCT`, switches to highest
///     `(eff_5h DESC, 7d DESC, id ASC)`.
///   - Double-Red: switches only to a slot with strictly better `(5h > 0, min(5h, 7d))`.
/// - Unknown model: stays on `active_id` unless it is at 0% (or excluded by catalog), or another
///   healthy non-0% candidate has strictly lower `running_total`; NEVER mutates `poolCurrent`.
#[allow(dead_code, clippy::too_many_arguments)]
pub fn select_account_for_new_session(
    root: &Path,
    state: &Value,
    quota_cache: &Value,
    pool_current: &BTreeMap<QuotaPool, String>,
    running_writers: &BTreeMap<(String, QuotaPool), usize>,
    model: &str,
    cfg: &AgyAutoSwitchConfig,
    now_ep: i64,
) -> AutoSwitchDecision {
    let running_totals = aggregate_running_totals(running_writers);
    select_account_for_new_session_with_totals_in(
        root,
        state,
        quota_cache,
        pool_current,
        running_writers,
        &running_totals,
        model,
        "",
        false,
        cfg,
        now_ep,
    )
}

#[allow(dead_code, clippy::too_many_arguments)]
pub fn select_account_for_new_session_in(
    root: &Path,
    state: &Value,
    quota_cache: &Value,
    pool_current: &BTreeMap<QuotaPool, String>,
    running_writers: &BTreeMap<(String, QuotaPool), usize>,
    model: &str,
    thinking: &str,
    check_catalog: bool,
    cfg: &AgyAutoSwitchConfig,
    now_ep: i64,
) -> AutoSwitchDecision {
    let running_totals = aggregate_running_totals(running_writers);
    select_account_for_new_session_with_totals_in(
        root,
        state,
        quota_cache,
        pool_current,
        running_writers,
        &running_totals,
        model,
        thinking,
        check_catalog,
        cfg,
        now_ep,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn select_account_for_new_session_with_totals_in(
    root: &Path,
    state: &Value,
    quota_cache: &Value,
    pool_current: &BTreeMap<QuotaPool, String>,
    running_writers: &BTreeMap<(String, QuotaPool), usize>,
    running_totals: &BTreeMap<String, usize>,
    model: &str,
    thinking: &str,
    check_catalog: bool,
    cfg: &AgyAutoSwitchConfig,
    now_ep: i64,
) -> AutoSwitchDecision {
    let active_id = state["active"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let pool = classify_model_pool(model);
    let eff_model = if check_catalog {
        effective_agy_model_id(model, thinking)
    } else {
        String::new()
    };
    let running_of = |id: &str| -> usize { running_totals.get(id).copied().unwrap_or(0) };

    let mut all_ids: Vec<String> = state["accounts"]
        .as_object()
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    all_ids.sort();

    if !is_auto_mode_state(state) {
        let reason = format!(
            "当前为固定号模式（{}），不自动切号",
            active_id.as_deref().unwrap_or("none")
        );
        return AutoSwitchDecision {
            selected_id: active_id.clone(),
            current_before: active_id,
            pool,
            pointer_changed: false,
            switched: None,
            reason,
        };
    }

    if all_ids.len() <= 1 {
        if check_catalog && !eff_model.is_empty() {
            if let Some(ref act) = active_id {
                if acct_known_missing_model(&quota_cache["accounts"][act], model, thinking, now_ep) {
                    return AutoSwitchDecision {
                        selected_id: None,
                        current_before: Some(act.clone()),
                        pool,
                        pointer_changed: false,
                        switched: None,
                        reason: format!("全部账号均不含 {eff_model}"),
                    };
                }
            }
        }
        return AutoSwitchDecision {
            selected_id: active_id.clone(),
            current_before: active_id,
            pool,
            pointer_changed: false,
            switched: None,
            reason: "仅配置 1 个账号，保持不变".to_string(),
        };
    }

    let all_healthy: Vec<String> = all_ids
        .iter()
        .filter(|id| check_slot_health(root, state, quota_cache, id).is_ok())
        .cloned()
        .collect();

    if all_healthy.is_empty() {
        return AutoSwitchDecision {
            selected_id: active_id.clone(),
            current_before: active_id,
            pool,
            pointer_changed: false,
            switched: None,
            reason: "无健康可用账号，沿用活跃号".to_string(),
        };
    }

    let healthy: Vec<String> = if check_catalog && !eff_model.is_empty() {
        all_healthy
            .iter()
            .filter(|id| {
                !acct_known_missing_model(&quota_cache["accounts"][id.as_str()], model, thinking, now_ep)
            })
            .cloned()
            .collect()
    } else {
        all_healthy.clone()
    };

    if healthy.is_empty() {
        return AutoSwitchDecision {
            selected_id: None,
            current_before: active_id,
            pool,
            pointer_changed: false,
            switched: None,
            reason: format!("全部健康账号均不含 {eff_model}"),
        };
    }

    let prior_ptr = pool
        .and_then(|p| pool_current.get(&p).cloned())
        .filter(|id| all_healthy.iter().any(|h| h == id))
        .or_else(|| active_id.clone());
    let prior_missing_model = check_catalog
        && !eff_model.is_empty()
        && prior_ptr.as_deref().is_some_and(|pid| {
            all_healthy.iter().any(|h| h == pid) && !healthy.iter().any(|h| h == pid)
        });

    if healthy.len() == 1 {
        let only = healthy[0].clone();
        if !prior_missing_model && active_id.as_deref() == Some(only.as_str()) {
            return AutoSwitchDecision {
                selected_id: Some(only.clone()),
                current_before: Some(only),
                pool,
                pointer_changed: false,
                switched: None,
                reason: "仅 1 个可用健康账号，保持不变".to_string(),
            };
        }
        let from = prior_ptr.clone().unwrap_or_else(|| only.clone());
        if from == only {
            return AutoSwitchDecision {
                selected_id: Some(only.clone()),
                current_before: Some(only),
                pool,
                pointer_changed: false,
                switched: None,
                reason: "仅 1 个可用健康账号，保持不变".to_string(),
            };
        }
        let reason = if prior_missing_model {
            format!("{from} 不含 {eff_model}，改用 {only}")
        } else {
            "仅 1 个健康可用号（原号不可用）".to_string()
        };
        return AutoSwitchDecision {
            selected_id: Some(only.clone()),
            current_before: Some(from.clone()),
            pool,
            pointer_changed: pool.is_some(),
            switched: Some(AgyAccountSwitch {
                kind: "auto".to_string(),
                from,
                to: only,
                model: prior_missing_model.then(|| eff_model.clone()),
                reason: reason.clone(),
                pool: pool.map(|p| p.key().to_string()),
                from_quota: None,
                to_quota: None,
                cache_age_secs: None,
            }),
            reason,
        };
    }

    // Unknown model: stay on `active_id` unless it is at 0% (or excluded by catalog) or another
    // healthy non-0% candidate has strictly lower `running_total`; NEVER overwrite `poolCurrent`.
    let Some(pool) = pool else {
        let base = active_id
            .as_ref()
            .filter(|a| healthy.iter().any(|h| h == *a))
            .cloned()
            .unwrap_or_else(|| healthy[0].clone());
        let base_zero = slot_has_any_zero_entry(&quota_cache["accounts"][&base], now_ep);
        let base_running = running_of(&base);
        let mut non_zero_alts: Vec<&String> = healthy
            .iter()
            .filter(|id| *id != &base && !slot_has_any_zero_entry(&quota_cache["accounts"][id.as_str()], now_ep))
            .collect();
        non_zero_alts.sort_by(|a, b| running_of(a).cmp(&running_of(b)).then_with(|| a.cmp(b)));

        if !base_zero {
            if let Some(alt) = non_zero_alts.first().copied().filter(|id| running_of(id) < base_running) {
                let alt_running = running_of(alt);
                let from = if prior_missing_model {
                    prior_ptr.unwrap_or_else(|| base.clone())
                } else {
                    base.clone()
                };
                let reason = if prior_missing_model {
                    format!(
                        "未知模型池：{from} 不含 {eff_model}，并发负载均衡分流至非 0% 槽位 {alt}（在跑 {alt_running}）"
                    )
                } else {
                    format!(
                        "未知模型池并发负载均衡：{from}（在跑 {base_running}），分流至非 0% 槽位 {alt}（在跑 {alt_running}）"
                    )
                };
                return AutoSwitchDecision {
                    selected_id: Some(alt.clone()),
                    current_before: Some(from.clone()),
                    pool: None,
                    pointer_changed: false,
                    switched: Some(AgyAccountSwitch {
                        kind: "auto".to_string(),
                        from,
                        to: alt.clone(),
                        model: prior_missing_model.then_some(eff_model),
                        reason: reason.clone(),
                        pool: None,
                        from_quota: None,
                        to_quota: None,
                        cache_age_secs: None,
                    }),
                    reason,
                };
            }
            if prior_missing_model {
                let from = prior_ptr.unwrap_or_else(|| base.clone());
                let reason = format!("未知模型池：{from} 不含 {eff_model}，分流至 {base}");
                return AutoSwitchDecision {
                    selected_id: Some(base.clone()),
                    current_before: Some(from.clone()),
                    pool: None,
                    pointer_changed: false,
                    switched: Some(AgyAccountSwitch {
                        kind: "auto".to_string(),
                        from,
                        to: base,
                        model: Some(eff_model),
                        reason: reason.clone(),
                        pool: None,
                        from_quota: None,
                        to_quota: None,
                        cache_age_secs: None,
                    }),
                    reason,
                };
            }
            return AutoSwitchDecision {
                selected_id: Some(base.clone()),
                current_before: Some(base),
                pool: None,
                pointer_changed: false,
                switched: None,
                reason: "未知模型池，沿用当前可用号".to_string(),
            };
        }
        if let Some(alt) = non_zero_alts.first().copied() {
            let from = if prior_missing_model {
                prior_ptr.unwrap_or_else(|| base.clone())
            } else {
                base.clone()
            };
            let alt_running = running_of(alt);
            let reason = format!(
                "未知模型池：{from} 不可用/存在 0% 池，分流至 {alt}（在跑 {alt_running}）"
            );
            return AutoSwitchDecision {
                selected_id: Some(alt.clone()),
                current_before: Some(from.clone()),
                pool: None,
                pointer_changed: false,
                switched: Some(AgyAccountSwitch {
                    kind: "auto".to_string(),
                    from,
                    to: alt.clone(),
                    model: prior_missing_model.then_some(eff_model),
                    reason: reason.clone(),
                    pool: None,
                    from_quota: None,
                    to_quota: None,
                    cache_age_secs: None,
                }),
                reason,
            };
        }
        return AutoSwitchDecision {
            selected_id: Some(base.clone()),
            current_before: Some(base),
            pool: None,
            pointer_changed: false,
            switched: None,
            reason: "未知模型池，无更优非 0% 槽位，沿用活跃号".to_string(),
        };
    };

    // Known pool: resolve current pointer (defaulting to active_id if unset or unhealthy/missing model).
    let stored_ptr = pool_current.get(&pool).cloned();
    let current_id = stored_ptr
        .as_ref()
        .filter(|id| healthy.iter().any(|h| h == *id))
        .cloned()
        .or_else(|| {
            active_id
                .as_ref()
                .filter(|id| healthy.iter().any(|h| h == *id))
                .cloned()
        })
        .unwrap_or_else(|| healthy[0].clone());

    let eval_of = |id: &str| -> PoolQuotaState {
        let k = running_writers.get(&(id.to_string(), pool)).copied().unwrap_or(0);
        evaluate_slot_pool(&quota_cache["accounts"][id], pool, cfg, k, now_ep)
    };
    let cur_eval = eval_of(&current_id);
    let cur_running = running_of(&current_id);
    let other_evals: Vec<(String, PoolQuotaState, usize)> = healthy
        .iter()
        .filter(|id| *id != &current_id)
        .map(|id| (id.clone(), eval_of(id), running_of(id)))
        .collect();

    // Level 1: STRICTLY higher tier (`tier(other) > tier(current)`).
    let mut higher: Vec<(String, PoolQuotaState, usize)> = other_evals
        .iter()
        .filter(|(_, ev, _)| ev.tier > cur_eval.tier)
        .cloned()
        .collect();

    if !higher.is_empty() {
        higher.sort_by(|(id_a, a, ra), (id_b, b, rb)| {
            b.tier
                .cmp(&a.tier)
                .then_with(|| ra.cmp(rb))
                .then_with(|| (!b.unknown).cmp(&(!a.unknown)))
                .then_with(|| {
                    b.eff_five_hour_pct
                        .unwrap_or(-1.0)
                        .total_cmp(&a.eff_five_hour_pct.unwrap_or(-1.0))
                })
                .then_with(|| {
                    b.weekly_pct
                        .unwrap_or(-1.0)
                        .total_cmp(&a.weekly_pct.unwrap_or(-1.0))
                })
                .then_with(|| id_a.cmp(id_b))
        });
        let (best_id, best_eval, best_running) = higher.remove(0);
        let from_id = if prior_missing_model {
            prior_ptr.clone().unwrap_or_else(|| current_id.clone())
        } else {
            current_id.clone()
        };
        let reason = if prior_missing_model {
            format!(
                "{from_id} 不含 {eff_model}，跨档改用 {}档 {best_id}（{}，在跑 {best_running}）",
                best_eval.tier.label_zh(),
                best_eval.format_short(),
            )
        } else {
            format!(
                "跨档切换：{} {}档（{}，在跑 {}），改用 {}档 {}（{}，在跑 {}）",
                current_id,
                cur_eval.tier.label_zh(),
                cur_eval.format_short(),
                cur_running,
                best_eval.tier.label_zh(),
                best_id,
                best_eval.format_short(),
                best_running,
            )
        };
        let switched = AgyAccountSwitch {
            kind: "auto".to_string(),
            from: from_id.clone(),
            to: best_id.clone(),
            model: prior_missing_model.then(|| eff_model.clone()),
            reason: reason.clone(),
            pool: Some(pool.key().to_string()),
            from_quota: (!prior_missing_model).then(|| cur_eval.to_quota_json()),
            to_quota: Some(best_eval.to_quota_json()),
            cache_age_secs: cur_eval.cache_age_secs.or(best_eval.cache_age_secs),
        };
        return AutoSwitchDecision {
            selected_id: Some(best_id),
            current_before: Some(from_id),
            pool: Some(pool),
            pointer_changed: true,
            switched: Some(switched),
            reason,
        };
    }

    // Level 2: Same-tier concurrency spread (zero hysteresis) for Green / Yellow slots.
    if cur_eval.tier >= QuotaTier::Yellow {
        let mut lower_load: Vec<(String, PoolQuotaState, usize)> = other_evals
            .iter()
            .filter(|(_, ev, r)| ev.tier == cur_eval.tier && *r < cur_running)
            .cloned()
            .collect();
        if !lower_load.is_empty() {
            lower_load.sort_by(|(id_a, a, ra), (id_b, b, rb)| {
                ra.cmp(rb)
                    .then_with(|| (!b.unknown).cmp(&(!a.unknown)))
                    .then_with(|| {
                        b.eff_five_hour_pct
                            .unwrap_or(-1.0)
                            .total_cmp(&a.eff_five_hour_pct.unwrap_or(-1.0))
                    })
                    .then_with(|| {
                        b.weekly_pct
                            .unwrap_or(-1.0)
                            .total_cmp(&a.weekly_pct.unwrap_or(-1.0))
                    })
                    .then_with(|| id_a.cmp(id_b))
            });
            let (best_id, best_eval, best_running) = lower_load.remove(0);
            let from_id = if prior_missing_model {
                prior_ptr.clone().unwrap_or_else(|| current_id.clone())
            } else {
                current_id.clone()
            };
            let reason = if prior_missing_model {
                format!(
                    "{from_id} 不含 {eff_model}，并发均衡改用 {}档 {best_id}（在跑 {best_running}，{}）",
                    best_eval.tier.label_zh(),
                    best_eval.format_short(),
                )
            } else {
                format!(
                    "并发负载均衡：{} {}档（在跑 {}，{}），分流至同档 {}（在跑 {}，{}）",
                    current_id,
                    cur_eval.tier.label_zh(),
                    cur_running,
                    cur_eval.format_short(),
                    best_id,
                    best_running,
                    best_eval.format_short(),
                )
            };
            let switched = AgyAccountSwitch {
                kind: "auto".to_string(),
                from: from_id.clone(),
                to: best_id.clone(),
                model: prior_missing_model.then(|| eff_model.clone()),
                reason: reason.clone(),
                pool: Some(pool.key().to_string()),
                from_quota: (!prior_missing_model).then(|| cur_eval.to_quota_json()),
                to_quota: Some(best_eval.to_quota_json()),
                cache_age_secs: cur_eval.cache_age_secs.or(best_eval.cache_age_secs),
            };
            return AutoSwitchDecision {
                selected_id: Some(best_id),
                current_before: Some(from_id),
                pool: Some(pool),
                pointer_changed: true,
                switched: Some(switched),
                reason,
            };
        }
    }

    // Level 3: Same-tier, same-concurrency Green quota balancing (with 15% 5h hysteresis).
    if cur_eval.tier == QuotaTier::Green && !cur_eval.unknown {
        if let Some(cur_eff5) = cur_eval.eff_five_hour_pct {
            let mut quota_better: Vec<(String, PoolQuotaState, usize, f64)> = other_evals
                .iter()
                .filter_map(|(id, ev, r)| {
                    if ev.tier != QuotaTier::Green || *r != cur_running || ev.unknown {
                        return None;
                    }
                    let other_eff5 = ev.eff_five_hour_pct?;
                    if other_eff5 >= cur_eff5 + LOAD_BALANCE_FIVE_HOUR_GAP_PCT {
                        Some((id.clone(), ev.clone(), *r, other_eff5 - cur_eff5))
                    } else {
                        None
                    }
                })
                .collect();
            if !quota_better.is_empty() {
                quota_better.sort_by(|(id_a, a, _, _), (id_b, b, _, _)| {
                    b.eff_five_hour_pct
                        .unwrap_or(-1.0)
                        .total_cmp(&a.eff_five_hour_pct.unwrap_or(-1.0))
                        .then_with(|| {
                            b.weekly_pct
                                .unwrap_or(-1.0)
                                .total_cmp(&a.weekly_pct.unwrap_or(-1.0))
                        })
                        .then_with(|| id_a.cmp(id_b))
                });
                let (best_id, best_eval, best_running, gap) = quota_better.remove(0);
                let from_id = if prior_missing_model {
                    prior_ptr.clone().unwrap_or_else(|| current_id.clone())
                } else {
                    current_id.clone()
                };
                let reason = if prior_missing_model {
                    format!(
                        "{from_id} 不含 {eff_model}，额度均衡改用 绿档 {best_id}（{}，5h 领先 +{gap:.0}%）",
                        best_eval.format_short(),
                    )
                } else {
                    format!(
                        "额度均衡：{} 绿档（{}，在跑 {}）落后 {}（{}，在跑 {}）5h 差值 {:.0}% ≥ {:.0}%，改用 {}",
                        current_id,
                        cur_eval.format_short(),
                        cur_running,
                        best_id,
                        best_eval.format_short(),
                        best_running,
                        gap,
                        LOAD_BALANCE_FIVE_HOUR_GAP_PCT,
                        best_id,
                    )
                };
                let switched = AgyAccountSwitch {
                    kind: "auto".to_string(),
                    from: from_id.clone(),
                    to: best_id.clone(),
                    model: prior_missing_model.then(|| eff_model.clone()),
                    reason: reason.clone(),
                    pool: Some(pool.key().to_string()),
                    from_quota: (!prior_missing_model).then(|| cur_eval.to_quota_json()),
                    to_quota: Some(best_eval.to_quota_json()),
                    cache_age_secs: cur_eval.cache_age_secs.or(best_eval.cache_age_secs),
                };
                return AutoSwitchDecision {
                    selected_id: Some(best_id),
                    current_before: Some(from_id),
                    pool: Some(pool),
                    pointer_changed: true,
                    switched: Some(switched),
                    reason,
                };
            }
        }
    }

    // Double-Red fallback: pick strictly better `(5h > 0, min(5h, 7d))`.
    if cur_eval.tier == QuotaTier::Red {
        let cur_key = red_tiebreak_key(&cur_eval);
        let mut better_red: Vec<(String, PoolQuotaState, (bool, i64))> = other_evals
            .iter()
            .map(|(id, ev, _)| {
                let key = red_tiebreak_key(ev);
                (id.clone(), ev.clone(), key)
            })
            .filter(|(_, _, key)| *key > cur_key)
            .collect();
        if !better_red.is_empty() {
            better_red.sort_by(|(id_a, _, ka), (id_b, _, kb)| kb.cmp(ka).then_with(|| id_a.cmp(id_b)));
            let (best_id, best_eval, _) = better_red.remove(0);
            let from_id = if prior_missing_model {
                prior_ptr.clone().unwrap_or_else(|| current_id.clone())
            } else {
                current_id.clone()
            };
            let reason = if prior_missing_model {
                format!(
                    "{from_id} 不含 {eff_model}，改用 {best_id}（{}）",
                    best_eval.format_short(),
                )
            } else {
                format!(
                    "双红档：{current_id}（{}），改用 {best_id}（{}）",
                    cur_eval.format_short(),
                    best_eval.format_short(),
                )
            };
            let switched = AgyAccountSwitch {
                kind: "auto".to_string(),
                from: from_id.clone(),
                to: best_id.clone(),
                model: prior_missing_model.then(|| eff_model.clone()),
                reason: reason.clone(),
                pool: Some(pool.key().to_string()),
                from_quota: (!prior_missing_model).then(|| cur_eval.to_quota_json()),
                to_quota: Some(best_eval.to_quota_json()),
                cache_age_secs: cur_eval.cache_age_secs.or(best_eval.cache_age_secs),
            };
            return AutoSwitchDecision {
                selected_id: Some(best_id),
                current_before: Some(from_id),
                pool: Some(pool),
                pointer_changed: true,
                switched: Some(switched),
                reason,
            };
        }
    }

    // Balanced same tier or tied Red: stay on current pointer
    // (or record switch if prior pointer lacked the model).
    if prior_missing_model {
        let from_id = prior_ptr.unwrap_or_else(|| current_id.clone());
        let reason = format!(
            "{from_id} 不含 {eff_model}，改用 {}档 {current_id}（{}）",
            cur_eval.tier.label_zh(),
            cur_eval.format_short(),
        );
        let switched = AgyAccountSwitch {
            kind: "auto".to_string(),
            from: from_id.clone(),
            to: current_id.clone(),
            model: Some(eff_model),
            reason: reason.clone(),
            pool: Some(pool.key().to_string()),
            from_quota: None,
            to_quota: Some(cur_eval.to_quota_json()),
            cache_age_secs: cur_eval.cache_age_secs,
        };
        return AutoSwitchDecision {
            selected_id: Some(current_id),
            current_before: Some(from_id),
            pool: Some(pool),
            pointer_changed: true,
            switched: Some(switched),
            reason,
        };
    }

    let reason = format!(
        "维持当前号 {current_id}：{}档（{}，在跑 {cur_running}），已达均衡/无更优备选",
        cur_eval.tier.label_zh(),
        cur_eval.format_short(),
    );
    AutoSwitchDecision {
        selected_id: Some(current_id.clone()),
        current_before: Some(current_id),
        pool: Some(pool),
        pointer_changed: false,
        switched: None,
        reason,
    }
}

/// Choose a distinct healthy target slot for mid-run exhaustion handoff or reviewer full-template retry.
/// - When `require_non_red == true` (reviewer): only accepts Green or Yellow candidates.
/// - When `require_non_red == false` (writer/read-only): prefers Green > Yellow, or Red with `5h > 0`
///   and not passively exhausted.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn select_handoff_target_in(
    root: &Path,
    state: &Value,
    quota_cache: &Value,
    running_writers: &BTreeMap<(String, QuotaPool), usize>,
    from_id: &str,
    model: &str,
    cfg: &AgyAutoSwitchConfig,
    now_ep: i64,
    require_non_red: bool,
) -> Option<String> {
    select_handoff_target_with_thinking_in(
        root,
        state,
        quota_cache,
        running_writers,
        from_id,
        model,
        "",
        cfg,
        now_ep,
        require_non_red,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn select_handoff_target_with_thinking_in(
    root: &Path,
    state: &Value,
    quota_cache: &Value,
    running_writers: &BTreeMap<(String, QuotaPool), usize>,
    from_id: &str,
    model: &str,
    thinking: &str,
    cfg: &AgyAutoSwitchConfig,
    now_ep: i64,
    require_non_red: bool,
) -> Option<String> {
    if !is_auto_mode_state(state) {
        return None;
    }
    let mut all_ids: Vec<String> = state["accounts"]
        .as_object()
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    all_ids.sort();
    let candidates: Vec<String> = all_ids
        .into_iter()
        .filter(|id| {
            id != from_id
                && check_slot_health(root, state, quota_cache, id).is_ok()
                && !acct_known_missing_model(&quota_cache["accounts"][id], model, thinking, now_ep)
        })
        .collect();
    if candidates.is_empty() {
        return None;
    }
    let Some(pool) = classify_model_pool(model) else {
        return candidates
            .into_iter()
            .find(|id| !slot_has_any_zero_entry(&quota_cache["accounts"][id.as_str()], now_ep));
    };
    let mut scored: Vec<(String, PoolQuotaState)> = candidates
        .into_iter()
        .map(|id| {
            let k = running_writers.get(&(id.clone(), pool)).copied().unwrap_or(0);
            let ev = evaluate_slot_pool(&quota_cache["accounts"][&id], pool, cfg, k, now_ep);
            (id, ev)
        })
        .filter(|(_, ev)| {
            if require_non_red {
                ev.tier > QuotaTier::Red
            } else {
                ev.tier > QuotaTier::Red
                    || (!ev.passive_exhausted && ev.raw_five_hour_pct.unwrap_or(0.0) > 0.0)
            }
        })
        .collect();
    if scored.is_empty() {
        return None;
    }
    scored.sort_by(|(id_a, a), (id_b, b)| {
        b.tier
            .cmp(&a.tier)
            .then_with(|| (!b.unknown).cmp(&(!a.unknown)))
            .then_with(|| {
                b.weekly_pct
                    .unwrap_or(-1.0)
                    .total_cmp(&a.weekly_pct.unwrap_or(-1.0))
            })
            .then_with(|| {
                b.eff_five_hour_pct
                    .unwrap_or(-1.0)
                    .total_cmp(&a.eff_five_hour_pct.unwrap_or(-1.0))
            })
            .then_with(|| id_a.cmp(id_b))
    });
    Some(scored.remove(0).0)
}

pub fn select_handoff_target(
    from_id: &str,
    model: &str,
    thinking: &str,
    exclude_run: Option<&Path>,
    require_non_red: bool,
) -> Option<String> {
    let root = accounts_root();
    if !accounts_meta_path(&root).is_file() {
        return None;
    }
    let state_root = state_dir();
    let cfg = load_agy_auto_switch_config();
    let state = load_state(&root);
    let quota_cache = load_quota_cache_in(&state_root);
    let running = count_running_writers(&state_root, exclude_run);
    select_handoff_target_with_thinking_in(
        &root,
        &state,
        &quota_cache,
        &running,
        from_id,
        model,
        thinking,
        &cfg,
        epoch() as i64,
        require_non_red,
    )
}

/// Select a distinct target `agy` account when a sticky reply's original account (`from_id`)
/// does not have `(model, thinking)` in its model catalog.
/// - Fixed mode (`delegate agy account use <id>`): returns the currently active slot if it is
///   distinct from `from_id`, healthy, and not known to lack the model.
/// - Auto mode (`delegate agy account use auto`): picks among healthy slots `!= from_id` that
///   are not known to lack the model, respecting `poolCurrent` hysteresis when equal-best.
#[allow(clippy::too_many_arguments)]
pub fn select_account_for_missing_model_in(
    root: &Path,
    state: &Value,
    quota_cache: &Value,
    pool_current: &BTreeMap<QuotaPool, String>,
    running_writers: &BTreeMap<(String, QuotaPool), usize>,
    from_id: &str,
    model: &str,
    thinking: &str,
    cfg: &AgyAutoSwitchConfig,
    now_ep: i64,
) -> Option<String> {
    let active_id = state["active"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if !is_auto_mode_state(state) {
        let act = active_id?;
        if act == from_id {
            return None;
        }
        if check_slot_health(root, state, quota_cache, &act).is_err() {
            return None;
        }
        if acct_known_missing_model(&quota_cache["accounts"][&act], model, thinking, now_ep) {
            return None;
        }
        return Some(act);
    }

    let mut all_ids: Vec<String> = state["accounts"]
        .as_object()
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    all_ids.sort();
    let candidates: Vec<String> = all_ids
        .into_iter()
        .filter(|id| {
            id != from_id
                && check_slot_health(root, state, quota_cache, id).is_ok()
                && !acct_known_missing_model(&quota_cache["accounts"][id], model, thinking, now_ep)
        })
        .collect();
    if candidates.is_empty() {
        return None;
    }
    if candidates.len() == 1 {
        return Some(candidates[0].clone());
    }

    let Some(pool) = classify_model_pool(model) else {
        if let Some(ref act) = active_id {
            if candidates.iter().any(|c| c == act)
                && !slot_has_any_zero_entry(&quota_cache["accounts"][act], now_ep)
            {
                return Some(act.clone());
            }
        }
        return candidates
            .iter()
            .find(|id| !slot_has_any_zero_entry(&quota_cache["accounts"][id.as_str()], now_ep))
            .cloned()
            .or_else(|| candidates.into_iter().next());
    };

    let mut scored: Vec<(String, PoolQuotaState)> = candidates
        .into_iter()
        .map(|id| {
            let k = running_writers.get(&(id.clone(), pool)).copied().unwrap_or(0);
            let ev = evaluate_slot_pool(&quota_cache["accounts"][&id], pool, cfg, k, now_ep);
            (id, ev)
        })
        .collect();

    let max_tier = scored.iter().map(|(_, ev)| ev.tier).max().unwrap_or(QuotaTier::Red);
    if let Some(cur) = pool_current.get(&pool) {
        if let Some((_, cur_ev)) = scored.iter().find(|(id, _)| id == cur) {
            if cur_ev.tier == max_tier && cur_ev.tier > QuotaTier::Red {
                return Some(cur.clone());
            }
        }
    }

    scored.sort_by(|(id_a, a), (id_b, b)| {
        b.tier
            .cmp(&a.tier)
            .then_with(|| (!b.unknown).cmp(&(!a.unknown)))
            .then_with(|| {
                b.weekly_pct
                    .unwrap_or(-1.0)
                    .total_cmp(&a.weekly_pct.unwrap_or(-1.0))
            })
            .then_with(|| {
                b.eff_five_hour_pct
                    .unwrap_or(-1.0)
                    .total_cmp(&a.eff_five_hour_pct.unwrap_or(-1.0))
            })
            .then_with(|| id_a.cmp(id_b))
    });
    Some(scored.remove(0).0)
}

pub fn select_account_for_missing_model(
    from_id: &str,
    model: &str,
    thinking: &str,
    exclude_run: Option<&Path>,
) -> Option<String> {
    let root = accounts_root();
    if !accounts_meta_path(&root).is_file() {
        return None;
    }
    let state_root = state_dir();
    let cfg = load_agy_auto_switch_config();
    let state = load_state(&root);
    let quota_cache = load_quota_cache_in(&state_root);
    let pool_cur = load_pool_current_in(&state_root);
    let running = count_running_writers(&state_root, exclude_run);
    select_account_for_missing_model_in(
        &root,
        &state,
        &quota_cache,
        &pool_cur,
        &running,
        from_id,
        model,
        thinking,
        &cfg,
        epoch() as i64,
    )
}

/// Format a human-readable one-line notice for `status`, `card`, `show`, and TUI when a run
/// switched `agy` accounts (`auto`, `handoff`, `model_missing`, or legacy `fallback`). Never prints emails.
pub fn format_account_switch_line(sw: &Value, is_reviewer: bool) -> Option<String> {
    if !sw.is_object() {
        return None;
    }
    let from = s(sw, "from");
    let to = s(sw, "to");
    let reason = s(sw, "reason");
    let kind = s(sw, "kind");
    if from.is_empty() || to.is_empty() {
        return None;
    }
    match kind {
        "auto" => {
            let prefix = if is_reviewer {
                "审查自动选号"
            } else {
                "自动选号"
            };
            if reason.is_empty() {
                Some(format!("{prefix}：{from} → {to}"))
            } else {
                Some(format!("{prefix}：{from} → {to}（{reason}）"))
            }
        }
        "handoff" => {
            let prefix = if is_reviewer {
                "审查换号重审"
            } else {
                "中途换号接力"
            };
            if reason.is_empty() {
                Some(format!("{prefix}：{from} → {to}"))
            } else {
                Some(format!("{prefix}：{from} → {to}（{reason}）"))
            }
        }
        "model_missing" => {
            let model = s(sw, "model");
            if !model.is_empty() {
                Some(format!("原账号 {from} 不含 {model}，已换到 {to} 开新会话"))
            } else if !reason.is_empty() {
                Some(reason.to_string())
            } else {
                Some(format!("原账号 {from} 不含所选模型，已换到 {to} 开新会话"))
            }
        }
        _ => {
            let detail = match (is_reviewer, reason.is_empty()) {
                (true, true) => "审查员".to_string(),
                (true, false) => format!("审查员：{reason}"),
                (false, true) => "原槽位不可用".to_string(),
                (false, false) => reason.to_string(),
            };
            Some(format!("本 run 已从 {from} 换到 {to}（{detail}）"))
        }
    }
}

/// Check whether a pinned `agy` slot is structurally unavailable (deleted, missing credentials,
/// or identity mismatch). Quota 0% NEVER triggers a silent fallback on an already-started session
/// because sessions are bound to their account; quota exhaustion is handled via explicit mid-run
/// new-session handoff instead.
pub(crate) fn check_pinned_slot_unavailability(
    root: &Path,
    state: &Value,
    quota_cache: &Value,
    pinned_id: &str,
    _model: &str,
    _now_ep: i64,
) -> Option<String> {
    if state["accounts"].get(pinned_id).is_none() {
        return Some("原槽位已删除".to_string());
    }
    let sdir = slot_dir(root, pinned_id);
    if !sdir.is_dir() {
        return Some("原槽位已删除".to_string());
    }
    if !slot_has_core_token(&sdir) {
        return Some("凭据失效".to_string());
    }
    let expected_email = s(&state["accounts"][pinned_id], "email").trim().to_string();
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
                        return Some("身份校验失败".to_string());
                    }
                }
            }
        }
        if cf.is_core_token && cred_file_valid_for_email(cf, &bytes, &expected_email) {
            valid_core += 1;
        }
    }
    if valid_core == 0 {
        return Some("凭据失效".to_string());
    }

    let acct_quota = &quota_cache["accounts"][pinned_id];
    if acct_quota.is_object() && b(acct_quota, "identityMismatch") {
        return Some("身份校验失败".to_string());
    }
    None
}


pub(super) fn resolve_pick_model_alias_from_docs(
    raw: &str,
    repo_doc: Option<&Value>,
    user_doc: Option<&Value>,
) -> (String, Option<String>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (String::new(), None);
    }
    let mut mapped_model: Option<String> = None;
    let mut alias_thinking: Option<String> = None;

    for doc in [repo_doc, user_doc].into_iter().flatten() {
        if let Some(entry) = doc.get("models").and_then(|m| m.get(trimmed)) {
            if let Some(mapped) = crate::models::alias_model(entry) {
                mapped_model = Some(mapped.to_string());
                alias_thinking = entry
                    .get("thinking")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .map(str::to_string);
                break;
            }
        }
    }

    let default_thinking = alias_thinking.or_else(|| {
        [repo_doc, user_doc]
            .into_iter()
            .flatten()
            .find_map(|doc| {
                doc.get("thinking")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .map(str::to_string)
            })
    });

    (
        mapped_model.unwrap_or_else(|| trimmed.to_string()),
        default_thinking,
    )
}

pub(super) fn resolve_pick_model_alias(raw: &str) -> (String, Option<String>) {
    // Try repo `.delegate.json` first, then user config `models` alias & `thinking` (strictly read-only).
    let repo_doc = env::current_dir()
        .ok()
        .and_then(|cwd| git_top(&cwd))
        .and_then(|top| crate::config::read_file(&top.join(".delegate.json")).ok().flatten());
    let user_doc = crate::config::read_file(&crate::config::user_path())
        .ok()
        .flatten();
    resolve_pick_model_alias_from_docs(raw, repo_doc.as_ref(), user_doc.as_ref())
}

/// Strictly read-only dry-run report for `delegate agy account pick [--model <alias>] [--thinking <level>] [--json]`.
/// Never creates a run, never queries `agy -p /usage` or `agy models`, never mutates state files.
#[cfg_attr(not(test), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
pub fn build_pick_report_in(
    root: &Path,
    state: &Value,
    quota_cache: &Value,
    pool_current: &BTreeMap<QuotaPool, String>,
    running_writers: &BTreeMap<(String, QuotaPool), usize>,
    model_input: Option<&str>,
    resolved_model: Option<&str>,
    cfg: &AgyAutoSwitchConfig,
    now_ep: i64,
) -> Value {
    build_pick_report_with_thinking_in(
        root,
        state,
        quota_cache,
        pool_current,
        running_writers,
        model_input,
        resolved_model,
        None,
        cfg,
        now_ep,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_pick_report_with_thinking_in(
    root: &Path,
    state: &Value,
    quota_cache: &Value,
    pool_current: &BTreeMap<QuotaPool, String>,
    running_writers: &BTreeMap<(String, QuotaPool), usize>,
    model_input: Option<&str>,
    resolved_model: Option<&str>,
    resolved_thinking: Option<&str>,
    cfg: &AgyAutoSwitchConfig,
    now_ep: i64,
) -> Value {
    let running_totals = aggregate_running_totals(running_writers);
    build_pick_report_with_totals_in(
        root,
        state,
        quota_cache,
        pool_current,
        running_writers,
        &running_totals,
        model_input,
        resolved_model,
        resolved_thinking,
        cfg,
        now_ep,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_pick_report_with_totals_in(
    root: &Path,
    state: &Value,
    quota_cache: &Value,
    pool_current: &BTreeMap<QuotaPool, String>,
    running_writers: &BTreeMap<(String, QuotaPool), usize>,
    running_totals: &BTreeMap<String, usize>,
    model_input: Option<&str>,
    resolved_model: Option<&str>,
    resolved_thinking: Option<&str>,
    cfg: &AgyAutoSwitchConfig,
    now_ep: i64,
) -> Value {
    let active_id = state["active"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut all_ids: Vec<String> = state["accounts"]
        .as_object()
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    all_ids.sort();

    let mut pool_cur_json = Map::new();
    for pool in QuotaPool::ALL {
        let cur = pool_current
            .get(&pool)
            .filter(|id| state["accounts"].get(id.as_str()).is_some())
            .cloned()
            .or_else(|| active_id.clone());
        if let Some(id) = cur {
            pool_cur_json.insert(pool.key().to_string(), json!(id));
        }
    }

    let mut accounts_json: Vec<Value> = Vec::new();
    for id in &all_ids {
        let health = check_slot_health(root, state, quota_cache, id);
        let acct_quota = &quota_cache["accounts"][id];
        let fetched_at = s(acct_quota, "fetchedAt").to_string();
        let fetched_ep = acct_quota["fetchedEpoch"].as_i64().unwrap_or(0);
        let age_secs = (fetched_ep > 0).then(|| (now_ep - fetched_ep).max(0));
        let running_total = running_totals.get(id).copied().unwrap_or(0);

        let mut pools_map = Map::new();
        for pool in QuotaPool::ALL {
            let k = running_writers.get(&(id.clone(), pool)).copied().unwrap_or(0);
            let ev = evaluate_slot_pool(acct_quota, pool, cfg, k, now_ep);
            pools_map.insert(
                pool.key().to_string(),
                json!({
                    "tier": ev.tier.as_str(),
                    "tierLabel": ev.tier.label_zh(),
                    "rawFiveHourPct": ev.raw_five_hour_pct,
                    "effectiveFiveHourPct": ev.eff_five_hour_pct,
                    "weeklyPct": ev.weekly_pct,
                    "runningWriters": ev.running_writers,
                    "passiveExhausted": ev.passive_exhausted,
                    "unknown": ev.unknown,
                }),
            );
        }
        accounts_json.push(json!({
            "id": id,
            "active": active_id.as_deref() == Some(id.as_str()),
            "healthy": health.is_ok(),
            "unhealthyReason": health.err(),
            "fetchedAt": fetched_at,
            "fetchedEpoch": fetched_ep,
            "ageSeconds": age_secs,
            "runningTotal": running_total,
            "pools": Value::Object(pools_map),
        }));
    }

    let mut picks_map = Map::new();
    for pool in QuotaPool::ALL {
        let probe_model = match pool {
            QuotaPool::Gemini => "agy/gemini",
            QuotaPool::ClaudeGpt => "agy/claude",
        };
        let dec = select_account_for_new_session_with_totals_in(
            root,
            state,
            quota_cache,
            pool_current,
            running_writers,
            running_totals,
            probe_model,
            "",
            false,
            cfg,
            now_ep,
        );
        picks_map.insert(
            pool.key().to_string(),
            json!({
                "pool": pool.key(),
                "poolLabel": pool.short_label(),
                "current": dec.current_before,
                "selected": dec.selected_id,
                "wouldSwitch": dec.switched.is_some(),
                "pointerChanged": dec.pointer_changed,
                "reason": dec.reason,
            }),
        );
    }

    let quota_updated_at = s(quota_cache, "updatedAt").to_string();
    let quota_updated_ep = quota_cache["updatedEpoch"].as_i64().unwrap_or(0);
    let quota_age_secs = (quota_updated_ep > 0).then(|| (now_ep - quota_updated_ep).max(0));
    let auto_mode = is_auto_mode_state(state);
    let mut auto_cfg_json = cfg.to_json();
    auto_cfg_json["enabled"] = json!(auto_mode);
    auto_cfg_json["mode"] = json!(if auto_mode { "auto" } else { "fixed" });

    let mut out = json!({
        "ok": true,
        "mode": if auto_mode { "auto" } else { "fixed" },
        "autoSwitch": auto_cfg_json,
        "active": active_id,
        "poolCurrent": Value::Object(pool_cur_json),
        "quotaUpdatedAt": quota_updated_at,
        "quotaAgeSeconds": quota_age_secs,
        "picks": Value::Object(picks_map),
        "accounts": accounts_json,
    });

    if let Some(raw_m) = model_input.filter(|m| !m.trim().is_empty()) {
        let res_m = resolved_model.unwrap_or(raw_m);
        let res_t = resolved_thinking.map(str::trim).unwrap_or("");
        let dec = select_account_for_new_session_with_totals_in(
            root,
            state,
            quota_cache,
            pool_current,
            running_writers,
            running_totals,
            res_m,
            res_t,
            true,
            cfg,
            now_ep,
        );
        out["model"] = json!(raw_m);
        out["resolvedModel"] = json!(res_m);
        if !res_t.is_empty() {
            out["thinking"] = json!(res_t);
            let eff = effective_agy_model_id(res_m, res_t);
            if !eff.is_empty() {
                out["effectiveModel"] = json!(eff);
            }
        }
        out["pool"] = json!(dec.pool.map(QuotaPool::key));
        out["current"] = json!(dec.current_before);
        out["selected"] = json!(dec.selected_id);
        out["wouldSwitch"] = json!(dec.switched.is_some());
        out["pointerChanged"] = json!(dec.pointer_changed);
        out["reason"] = json!(dec.reason);
    }
    out
}

pub(super) fn format_pick_pool_eval_cell(pool_obj: &Value) -> String {
    let tier = s(pool_obj, "tierLabel");
    if b(pool_obj, "passiveExhausted") {
        return format!("{tier}(被动0%)");
    }
    if b(pool_obj, "unknown") {
        return format!("{tier}(未知)");
    }
    let eff5 = pool_obj["effectiveFiveHourPct"]
        .as_f64()
        .map(|v| format!("{:.0}%", v))
        .unwrap_or_else(|| "-".to_string());
    let wk = pool_obj["weeklyPct"]
        .as_f64()
        .map(|v| format!("{:.0}%", v))
        .unwrap_or_else(|| "-".to_string());
    let rw = pool_obj["runningWriters"].as_u64().unwrap_or(0);
    if rw > 0 {
        let raw5 = pool_obj["rawFiveHourPct"]
            .as_f64()
            .map(|v| format!("{:.0}%", v))
            .unwrap_or_else(|| "-".to_string());
        format!("{tier}(5h:{eff5}[原{raw5},在跑{rw}] 7d:{wk})")
    } else {
        format!("{tier}(5h:{eff5} 7d:{wk})")
    }
}

pub(super) fn format_pick_header_line(is_auto: bool, status_lbl: &str, active: &str, cache_info: &str) -> String {
    let slot_part = if is_auto {
        format!("委派回退槽：{active}（auto 委派独立均衡，不影响主控登录）")
    } else {
        format!("委派固定槽：{active}")
    };
    format!("模式：{status_lbl} · {slot_part} · 缓存：{cache_info}")
}

