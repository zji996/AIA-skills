use crate::common::*;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

pub struct Config {
    pub value: Value,
    pub sources: Vec<&'static str>,
    pub ignored: Vec<&'static str>,
    pub origins: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AgyAutoSwitchConfig {
    pub five_hour_min_pct: f64,
    pub weekly_min_pct: f64,
    pub refresh_minutes: u64,
    pub per_run_reserve_pct: f64,
}

impl Default for AgyAutoSwitchConfig {
    fn default() -> Self {
        Self {
            five_hour_min_pct: 30.0,
            weekly_min_pct: 30.0,
            refresh_minutes: 15,
            per_run_reserve_pct: 5.0,
        }
    }
}

impl AgyAutoSwitchConfig {
    pub fn to_json(&self) -> Value {
        json!({
            "fiveHourMinPct": self.five_hour_min_pct,
            "weeklyMinPct": self.weekly_min_pct,
            "refreshMinutes": self.refresh_minutes,
            "perRunReservePct": self.per_run_reserve_pct,
        })
    }
}

pub fn parse_agy_auto_switch(v: Option<&Value>) -> AgyAutoSwitchConfig {
    let mut cfg = AgyAutoSwitchConfig::default();
    let Some(map) = v.and_then(Value::as_object) else {
        return cfg;
    };
    if let Some(fh) = map
        .get("fiveHourMinPct")
        .and_then(Value::as_f64)
        .filter(|x| x.is_finite() && (0.0..=100.0).contains(x))
    {
        cfg.five_hour_min_pct = fh;
    }
    if let Some(wk) = map
        .get("weeklyMinPct")
        .and_then(Value::as_f64)
        .filter(|x| x.is_finite() && (0.0..=100.0).contains(x))
    {
        cfg.weekly_min_pct = wk;
    }
    if let Some(rm) = map
        .get("refreshMinutes")
        .and_then(Value::as_u64)
        .filter(|&x| (1..=1440).contains(&x))
    {
        cfg.refresh_minutes = rm;
    }
    if let Some(pr) = map
        .get("perRunReservePct")
        .and_then(Value::as_f64)
        .filter(|x| x.is_finite() && (0.0..=100.0).contains(x))
    {
        cfg.per_run_reserve_pct = pr;
    }
    cfg
}

pub fn load_agy_auto_switch_config() -> AgyAutoSwitchConfig {
    let Ok(Some(doc)) = read_file(&user_path()) else {
        return AgyAutoSwitchConfig::default();
    };
    parse_agy_auto_switch(doc.get("agy").and_then(|a| a.get("autoSwitch")))
}

fn text_value(value: &Value) -> bool {
    value.as_str().is_some_and(|s| !s.contains('\0'))
        || value.as_array().is_some_and(|a| {
            a.iter()
                .all(|v| v.as_str().is_some_and(|s| !s.contains('\0')))
        })
}

fn standing_object(value: &Value) -> Value {
    if value.is_object() {
        value.clone()
    } else {
        json!({"all": value})
    }
}

fn valid_duration(value: &Value, allow_zero: bool) -> bool {
    value
        .as_str()
        .is_some_and(|s| (allow_zero && s == "0") || seconds(s).is_ok())
}

pub fn text_lines(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        text.to_string()
    } else {
        value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

pub fn user_path() -> PathBuf {
    crate::common::config_dir().join("config.json")
}

pub fn read_file(path: &Path) -> Res<Option<Value>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: config: {e}", path.display())),
    };
    let value: Value =
        serde_json::from_str(&text).map_err(|e| format!("{}: config JSON: {e}", path.display()))?;
    if !value.is_object() {
        return Err(format!("{}: config must be a JSON object", path.display()));
    }
    Ok(Some(value))
}

pub fn validate(value: &Value, path: &Path, repo: bool) -> Res<()> {
    let check = || -> Res<()> {
        crate::remote::validate(value.get("remote"), repo)?;
        crate::disk::validate_config(value.get("disk"), repo)?;
        if let Some(v) = value.get("agy") {
            let map = v.as_object().ok_or("agy must be an object")?;
            if map
                .keys()
                .any(|key| !["agent", "autoSwitch"].contains(&key.as_str()))
            {
                return Err("agy has unknown fields".into());
            }
            if let Some(agent) = map.get("agent") {
                let name = agent.as_str().ok_or("agy.agent must be a string")?;
                crate::agy::validate_agent(name)?;
            }
            if let Some(asw) = map.get("autoSwitch") {
                if repo {
                    return Err(
                        "agy.autoSwitch is only allowed in user config (~/.config/delegate/config.json), not in repository .delegate.json"
                            .into(),
                    );
                }
                let amap = asw
                    .as_object()
                    .ok_or("agy.autoSwitch must be an object")?;
                if amap.contains_key("enabled") {
                    return Err(
                        "agy.autoSwitch.enabled has been removed; use `delegate agy account use auto` (or `use <id>`) instead"
                            .into(),
                    );
                }
                let allowed = [
                    "fiveHourMinPct",
                    "weeklyMinPct",
                    "refreshMinutes",
                    "perRunReservePct",
                ];
                if amap.keys().any(|k| !allowed.contains(&k.as_str())) {
                    return Err("agy.autoSwitch has unknown fields".into());
                }
                for key in ["fiveHourMinPct", "weeklyMinPct", "perRunReservePct"] {
                    if let Some(val) = amap.get(key) {
                        let ok = val
                            .as_f64()
                            .is_some_and(|x| x.is_finite() && (0.0..=100.0).contains(&x));
                        if !ok {
                            return Err(format!("agy.autoSwitch.{key} must be a number in 0..=100"));
                        }
                    }
                }
                if let Some(rm) = amap.get("refreshMinutes") {
                    let ok = rm.as_u64().is_some_and(|x| (1..=1440).contains(&x));
                    if !ok {
                        return Err(
                            "agy.autoSwitch.refreshMinutes must be an integer in 1..=1440".into(),
                        );
                    }
                }
            }
        }
        if let Some(v) = value.get("stall") {
            let map = v.as_object().ok_or("stall must be an object")?;
            for key in ["idle", "command", "accept"] {
                if let Some(item) = map.get(key) {
                    if !valid_duration(item, true) {
                        return Err(format!("stall.{key} must be a duration or \"0\""));
                    }
                }
            }
            if map
                .keys()
                .any(|key| !["idle", "command", "accept"].contains(&key.as_str()))
            {
                return Err("stall has unknown fields".into());
            }
        }
        if let Some(v) = value.get("checkIn") {
            if !valid_duration(v, true) {
                return Err("checkIn must be a duration or \"0\"".into());
            }
        }
        if let Some(v) = value.get("standing") {
            let valid = if let Some(map) = v.as_object() {
                map.iter().all(|(k, v)| {
                    ["all", "write", "readOnly"].contains(&k.as_str()) && text_value(v)
                })
            } else {
                text_value(v)
            };
            if !valid {
                return Err(
                    "standing must be text, text array, or {all, write, readOnly} text fields"
                        .into(),
                );
            }
        }
        if value.get("resultChars").is_some_and(|v| {
            !v.as_u64()
                .is_some_and(|n| n > 0 && usize::try_from(n).is_ok())
        }) {
            return Err("resultChars must be a positive integer".into());
        }
        if let Some(v) = value.get("cleanupKeepExecutables") {
            if !v.as_array().is_some_and(|a| {
                a.iter().all(|v| {
                    v.as_str()
                        .is_some_and(|s| !s.is_empty() && !s.contains(['/', '\0']))
                })
            }) {
                return Err("cleanupKeepExecutables must be an array of executable names".into());
            }
        }
        if let Some(v) = value.get("defaults") {
            let map = v.as_object().ok_or("defaults must be an object")?;
            for (k, v) in map {
                let valid = match k.as_str() {
                    "worktree" | "keepCommits" => v.is_boolean(),
                    "protect" | "acceptAlso" => v.as_array().is_some_and(|a| {
                        a.iter().all(|v| {
                            v.as_str()
                                .is_some_and(|s| !s.trim().is_empty() && !s.contains('\0'))
                        })
                    }),
                    "timeout" => v.as_str().is_some_and(|s| seconds(s).is_ok()),
                    "evidence" => v.as_str().is_some_and(|s| !s.contains('\0')),
                    _ => false,
                };
                if !valid {
                    return Err(format!("invalid defaults.{k}"));
                }
                if k == "protect" {
                    let mut paths = v
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect();
                    crate::launch::normalize_protect(&mut paths)
                        .map_err(|e| format!("invalid defaults.protect: {e}"))?;
                }
            }
        }
        if let Some(env) = value.get("env").filter(|v| !v.is_null()) {
            let map = env.as_object().ok_or("env must map names to strings")?;
            for (key, val) in map {
                if key.is_empty()
                    || key.contains(['=', '\0'])
                    || !val.as_str().is_some_and(|v| !v.contains('\0'))
                {
                    return Err(format!(
                        "env must map names to strings: env.{key} must have a valid name and string without NUL"
                    ));
                }
            }
        }
        for key in ["accept", "evidence"] {
            if value
                .get(key)
                .is_some_and(|v| !v.as_str().is_some_and(|s| !s.contains('\0')))
            {
                return Err(format!("{key} must be a string without NUL"));
            }
        }
        if let Some(v) = value.get("acceptTimeout") {
            if !valid_duration(v, false) {
                return Err("acceptTimeout must be a positive duration".into());
            }
        }
        if value
            .get("maxRework")
            .is_some_and(|v| !v.is_null() && v.as_u64().is_none())
        {
            return Err("maxRework must be a non-negative integer or null".into());
        }
        for key in ["maxActive", "maxHeavy", "repoMaxActive"] {
            if value.get(key).is_some_and(|v| v.as_u64().is_none()) {
                return Err(format!(
                    "{key} must be a non-negative integer (0 = unlimited)"
                ));
            }
        }
        if let Some(v) = value.get("heavyJobs") {
            if !v.is_null()
                && !v
                    .as_u64()
                    .is_some_and(|n| n >= 1 && usize::try_from(n).is_ok())
            {
                return Err("heavyJobs must be a positive integer or null".into());
            }
        }
        if let Some(level) = value.get("thinking") {
            crate::models::validate_thinking(level.as_str().ok_or("thinking must be a string")?)?;
        }
        if let Some(aliases) = value.get("models") {
            for (name, id) in aliases
                .as_object()
                .ok_or("models must be an alias object")?
            {
                if name.is_empty() || name.contains(['/', ':', ' ', '\0']) {
                    return Err(format!("invalid model alias {name}"));
                }
                if id.is_object() {
                    if id
                        .as_object()
                        .unwrap()
                        .keys()
                        .any(|k| !["model", "thinking", "cost"].contains(&k.as_str()))
                    {
                        return Err(format!("models.{name}: unknown alias field"));
                    }
                    if let Some(level) = id.get("thinking") {
                        crate::models::validate_thinking(
                            level.as_str().ok_or("alias thinking must be a string")?,
                        )?;
                    }
                    if let Some(cost) = id.get("cost") {
                        let cost_str = cost.as_str().ok_or_else(|| {
                            format!(
                                "models.{name}.cost must be a string ({})",
                                crate::models::COSTS.join("|")
                            )
                        })?;
                        crate::models::validate_cost(cost_str)
                            .map_err(|e| format!("models.{name}.cost: {e}"))?;
                    }
                }
                let id = crate::models::alias_model(id)
                    .ok_or("models aliases must map to provider/id strings or {model, thinking?, cost?}")?;
                crate::models::validate_model(id)?;
                if !id.contains('/') {
                    return Err(format!("models.{name}: expected provider/id"));
                }
            }
        }
        if let Some(tiers) = value.get("tiers") {
            let tiers = tiers.as_object().ok_or("tiers must be an object")?;
            for (tier, model) in tiers {
                if !crate::agents::ALL_TIERS.contains(&tier.as_str()) {
                    return Err(format!(
                        "tiers.{tier}: unknown tier (scout, review or write)"
                    ));
                }
                validate_tier(tier, model)?;
            }
        }
        if let Some(class_models) = value.get("classModels") {
            if !class_models.is_null() {
                let map = class_models.as_object().ok_or(
                    "classModels must be an object mapping class names to model aliases",
                )?;
                for (class, model) in map {
                    crate::fit::validate_class(class)
                        .map_err(|e| format!("classModels.{class}: {e}"))?;
                    let model = model
                        .as_str()
                        .ok_or_else(|| format!("classModels.{class}: model must be a string"))?;
                    crate::models::validate_model(model)
                        .map_err(|e| format!("classModels.{class}: {e}"))?;
                }
            }
        }
        crate::deny::validate_config(value.get("agentDeny"), repo)?;
        if let Some(v) = value.get("measure") {
            let rules = v.as_array().ok_or("measure must be a list")?;
            for argv in rules {
                crate::measure::validate_argv(argv).map_err(|e| format!("measure: {e}"))?;
            }
        }
        if let Some(v) = value.get("measureCpus") {
            let cpus = v.as_str().ok_or("measureCpus must be a CPU list string")?;
            crate::measure::parse_cpus(cpus).map_err(|e| format!("measureCpus: {e}"))?;
        }
        if let Some(resources) = value.get("resources") {
            let resources = resources.as_object().ok_or("resources must be an object")?;
            for (name, spec) in resources {
                if name.is_empty()
                    || !name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                {
                    return Err(format!("resources.{name}: invalid resource name"));
                }
                let commands = spec["commands"]
                    .as_array()
                    .ok_or_else(|| format!("resources.{name}.commands must be a list"))?;
                for argv in commands {
                    let rule = json!({"argv":argv,"hint":"resource"});
                    crate::deny::validate(Some(&json!([rule])))?;
                }
            }
        }
        if let Some(v) = value.get("acceptBlind") {
            if !v.as_array().is_some_and(|a| {
                a.iter().all(|v| {
                    v.as_str()
                        .is_some_and(|s| !s.is_empty() && !s.contains('\0'))
                })
            }) {
                return Err("acceptBlind must be a list of non-empty globs".into());
            }
        }
        if let Some(v) = value.get("briefCheck") {
            if !v.is_boolean() {
                return Err("briefCheck must be a boolean".into());
            }
        }
        if let Some(v) = value.get("scoutFirst") {
            if !v.is_boolean() {
                return Err("scoutFirst must be a boolean".into());
            }
        }
        if let Some(v) = value.get("autoCard") {
            if !v.is_boolean() {
                return Err("autoCard must be a boolean".into());
            }
        }
        if let Some(v) = value.get("work") {
            if !v.is_null() {
                let map = v.as_object().ok_or("work must be an object")?;
                if map.keys().any(|key| key != "autoCard") {
                    return Err("work has unknown fields".into());
                }
                if let Some(ac) = map.get("autoCard") {
                    if !ac.is_boolean() {
                        return Err("work.autoCard must be a boolean".into());
                    }
                }
            }
        }
        crate::cmd_out::validate_config(value.get("cmdOut"))?;
        crate::review::validate_review_config(value.get("review"))?;
        crate::review::validate_controller_review_paths(value.get("controllerReviewPaths"))?;
        crate::accept::validate_accept_rules(value.get("acceptRules"))?;
        crate::card::validate_risk_rules(value.get("riskRules"))?;
        crate::card::validate_diff_categories(value.get("diffCategories"))?;
        Ok(())
    };
    check().map_err(|e| format!("{}: {e}", path.display()))?;
    if repo {
        crate::worktree::work_config(value, path)?;
        crate::worktree::generated_config(value, path)?;
        crate::worktree::append_only_config(value, path)?;
        match value.get("applyVerify") {
            None | Some(Value::Null) | Some(Value::Bool(_)) => {}
            Some(Value::String(s)) if !s.trim().is_empty() && !s.contains('\0') => {}
            _ => {
                return Err(format!(
                    "{}: applyVerify must be true, false or a command",
                    path.display()
                ))
            }
        }
        match value.get("board") {
            None | Some(Value::Null) => {}
            Some(Value::String(s)) if !s.trim().is_empty() && !s.contains('\0') => {}
            _ => {
                return Err(format!(
                    "{}: board must be a non-empty file path string or null",
                    path.display()
                ))
            }
        }
        crate::merge::validate_merge_accept(value.get("mergeAccept"))
            .map_err(|e| format!("{}: {e}", path.display()))?;
        crate::merge::validate_auto_merge(value.get("autoMerge"))
            .map_err(|e| format!("{}: {e}", path.display()))?;
        crate::radar::validate_radar_config(value.get("radar"))
            .map_err(|e| format!("{}: {e}", path.display()))?;
        validate_areas_config(value.get("areas"))
            .map_err(|e| format!("{}: {e}", path.display()))?;
        validate_fill_config(value.get("fill"))
            .map_err(|e| format!("{}: {e}", path.display()))?;
        validate_hotspots_config(value.get("hotspots"))
            .map_err(|e| format!("{}: {e}", path.display()))?;
        validate_design_paths_config(value.get("designPaths"))
            .map_err(|e| format!("{}: {e}", path.display()))?;
        validate_owner_drop_config(value.get("ownerDrop"))
            .map_err(|e| format!("{}: {e}", path.display()))?;
        crate::lines::validate_line_stats_config(value.get("lineStats"))
            .map_err(|e| format!("{}: {e}", path.display()))?;
        crate::tables::validate_tables_config(value.get("tables"))
            .map_err(|e| format!("{}: {e}", path.display()))?;
    } else if value.get("ownerDrop").is_some() {
        return Err(format!(
            "{}: ownerDrop is only allowed in repository .delegate.json",
            path.display()
        ));
    }
    Ok(())
}

pub const DEFAULT_FILL_MAX_INFRA_DOCS_SHARE: f64 = 0.3;

#[derive(Clone, Debug, PartialEq)]
pub struct FillConfig {
    pub target: usize,
    pub max_infra_docs_share: f64,
}

/// Validate repository-only `fill` config: `{"target": 6, "maxInfraDocsShare": 0.3}`.
pub fn validate_fill_config(v: Option<&Value>) -> Res<()> {
    let Some(val) = v else {
        return Ok(());
    };
    if val.is_null() {
        return Ok(());
    }
    let Some(obj) = val.as_object() else {
        return Err("fill must be an object {\"target\": N, \"maxInfraDocsShare\": 0.3}".into());
    };
    for key in obj.keys() {
        if !["target", "maxInfraDocsShare"].contains(&key.as_str()) {
            return Err(format!("fill: unknown field '{key}'"));
        }
    }
    let Some(target) = obj.get("target") else {
        return Err("fill.target must be a non-negative integer".into());
    };
    if !target
        .as_u64()
        .is_some_and(|n| usize::try_from(n).is_ok())
    {
        return Err("fill.target must be a non-negative integer".into());
    }
    if let Some(share) = obj.get("maxInfraDocsShare") {
        if !share
            .as_f64()
            .is_some_and(|x| x.is_finite() && (0.0..=1.0).contains(&x))
        {
            return Err("fill.maxInfraDocsShare must be a number between 0.0 and 1.0".into());
        }
    }
    Ok(())
}

/// Parse repository-level `fill` config. Returns `None` when absent, null, or `target == 0`.
pub fn parse_fill_config(v: Option<&Value>) -> Option<FillConfig> {
    let obj = v?.as_object()?;
    let target = obj.get("target")?.as_u64().and_then(|n| usize::try_from(n).ok())?;
    if target == 0 {
        return None;
    }
    let max_infra_docs_share = obj
        .get("maxInfraDocsShare")
        .and_then(Value::as_f64)
        .filter(|x| x.is_finite() && (0.0..=1.0).contains(x))
        .unwrap_or(DEFAULT_FILL_MAX_INFRA_DOCS_SHARE);
    Some(FillConfig {
        target,
        max_infra_docs_share,
    })
}

/// Validate repository-only `hotspots` config: list of frequently conflicting file paths.
pub fn validate_hotspots_config(v: Option<&Value>) -> Res<()> {
    let Some(val) = v else {
        return Ok(());
    };
    if val.is_null() {
        return Ok(());
    }
    let Some(arr) = val.as_array() else {
        return Err("hotspots must be an array of non-empty path strings".into());
    };
    for item in arr {
        let Some(s) = item.as_str() else {
            return Err("hotspots must contain only non-empty path strings".into());
        };
        let clean = s.trim().trim_start_matches("./");
        if clean.is_empty() || s.contains('\0') {
            return Err("hotspots contains an empty or invalid path".into());
        }
    }
    Ok(())
}

/// Parse repository-level `hotspots` paths (normalized by trimming whitespace and leading `./`).
pub fn parse_hotspots_config(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|s| s.trim().trim_start_matches("./").to_string())
        .filter(|s| !s.is_empty() && !s.contains('\0'))
        .collect()
}

/// Validate repository-only `designPaths` config: `["apps/ui-sandbox/"]`.
pub fn validate_design_paths_config(v: Option<&Value>) -> Res<()> {
    let Some(val) = v else {
        return Ok(());
    };
    if val.is_null() {
        return Ok(());
    }
    let Some(arr) = val.as_array() else {
        return Err("designPaths must be an array of non-empty path strings".into());
    };
    for item in arr {
        let Some(s) = item.as_str() else {
            return Err("designPaths must contain only non-empty path strings".into());
        };
        let clean = s.trim().trim_start_matches("./");
        if clean.is_empty() || s.contains('\0') {
            return Err("designPaths contains an empty or invalid path".into());
        }
    }
    Ok(())
}

/// Validate a repository-relative drop path (used by `.delegate.json` `ownerDrop` and `--drop-path`).
/// Rejects empty strings, NUL/newlines, absolute paths, and any `..` traversal segment.
/// Returns normalized relative path without leading `./` or trailing `/`.
pub fn validate_relative_drop_path(raw: &str, field_name: &str) -> Res<String> {
    if raw.contains(['\0', '\n', '\r']) {
        return Err(format!("{field_name} contains invalid control characters"));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("{field_name} contains an empty path"));
    }
    if trimmed.starts_with('/') || trimmed.starts_with('\\') || Path::new(trimmed).is_absolute() {
        return Err(format!(
            "{field_name} must be a relative path (got absolute path '{trimmed}')"
        ));
    }
    let mut parts: Vec<&str> = Vec::new();
    for seg in trimmed.split(['/', '\\']) {
        match seg {
            "" | "." => continue,
            ".." => {
                return Err(format!(
                    "{field_name} must not contain '..' path segments (got '{trimmed}')"
                ));
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return Err(format!("{field_name} contains an empty or '.' path"));
    }
    Ok(parts.join("/"))
}

/// Validate repository-only `ownerDrop` config: `["tmp/"]`.
pub fn validate_owner_drop_config(v: Option<&Value>) -> Res<()> {
    let Some(val) = v else {
        return Ok(());
    };
    if val.is_null() {
        return Ok(());
    }
    let Some(arr) = val.as_array() else {
        return Err("ownerDrop must be an array of non-empty relative path strings".into());
    };
    for item in arr {
        let Some(s) = item.as_str() else {
            return Err("ownerDrop must contain only non-empty relative path strings".into());
        };
        validate_relative_drop_path(s, "ownerDrop")?;
    }
    Ok(())
}

/// Parse repository-level `ownerDrop` paths (normalized relative paths without trailing `/`, deduplicated).
pub fn parse_owner_drop_config(v: Option<&Value>) -> Vec<String> {
    let mut out = Vec::new();
    for item in v.and_then(Value::as_array).into_iter().flatten() {
        if let Some(raw) = item.as_str() {
            if let Ok(norm) = validate_relative_drop_path(raw, "ownerDrop") {
                if !out.contains(&norm) {
                    out.push(norm);
                }
            }
        }
    }
    out
}

/// Read repository-level `ownerDrop` entries directly from `<repo>/.delegate.json` (zero locks, zero git).
pub fn load_repo_owner_drop(repo_root: &Path) -> Vec<String> {
    if repo_root.as_os_str().is_empty() {
        return Vec::new();
    }
    let cfg_path = repo_root.join(".delegate.json");
    let Ok(Some(val)) = read_file(&cfg_path) else {
        return Vec::new();
    };
    parse_owner_drop_config(val.get("ownerDrop"))
}

/// Read the first configured `ownerDrop` entry formatted for display (e.g. `tmp/`), or `None` if unconfigured.
pub fn load_repo_owner_drop_first_display(repo_root: &Path) -> Option<String> {
    if repo_root.as_os_str().is_empty() {
        return None;
    }
    let cfg_path = repo_root.join(".delegate.json");
    let Ok(Some(val)) = read_file(&cfg_path) else {
        return None;
    };
    for item in val.get("ownerDrop").and_then(Value::as_array).into_iter().flatten() {
        if let Some(raw) = item.as_str() {
            if let Ok(norm) = validate_relative_drop_path(raw, "ownerDrop") {
                return if raw.trim().ends_with('/') {
                    Some(format!("{norm}/"))
                } else {
                    Some(norm)
                };
            }
        }
    }
    None
}

/// Validate repository-only `areas` config for deterministic L0 experience A/B alternation:
/// `{"<area>": {"paths": ["crates/delegate/"], "l0": ".local/notes/areas/delegate.l0.md"}}`
/// (also accepts single string `"paths"` or `"prefix"`).
pub fn validate_areas_config(v: Option<&Value>) -> Res<()> {
    let Some(val) = v else {
        return Ok(());
    };
    if val.is_null() {
        return Ok(());
    }
    let Some(map) = val.as_object() else {
        return Err("areas must be an object mapping area names to {paths, l0}".into());
    };
    for (name, spec) in map {
        if name.is_empty()
            || name
                .chars()
                .any(|c| c.is_whitespace() || c.is_control() || c == '/')
        {
            return Err(format!("areas.{name}: invalid area name"));
        }
        let Some(obj) = spec.as_object() else {
            return Err(format!("areas.{name} must be an object with paths and l0"));
        };
        for key in obj.keys() {
            if !["paths", "prefix", "l0"].contains(&key.as_str()) {
                return Err(format!("areas.{name}: unknown field '{key}'"));
            }
        }
        let mut prefixes = Vec::new();
        if let Some(p) = obj.get("paths") {
            match p {
                Value::String(s) => prefixes.push(s.as_str()),
                Value::Array(arr) => {
                    for item in arr {
                        let Some(s) = item.as_str() else {
                            return Err(format!(
                                "areas.{name}.paths must contain non-empty strings"
                            ));
                        };
                        prefixes.push(s);
                    }
                }
                _ => {
                    return Err(format!(
                        "areas.{name}.paths must be a string or list of strings"
                    ));
                }
            }
        }
        if let Some(p) = obj.get("prefix") {
            let Some(s) = p.as_str() else {
                return Err(format!("areas.{name}.prefix must be a non-empty string"));
            };
            prefixes.push(s);
        }
        if prefixes.is_empty() {
            return Err(format!(
                "areas.{name} requires non-empty paths (or prefix)"
            ));
        }
        for pref in prefixes {
            let clean = pref.trim().trim_start_matches("./");
            if clean.is_empty() || pref.contains('\0') {
                return Err(format!(
                    "areas.{name}.paths contains an empty or invalid prefix"
                ));
            }
        }
        let Some(l0) = obj.get("l0").and_then(Value::as_str) else {
            return Err(format!("areas.{name}.l0 must be a non-empty path string"));
        };
        let l0_trim = l0.trim();
        if l0_trim.is_empty() || l0.contains('\0') {
            return Err(format!("areas.{name}.l0 must be a non-empty path string"));
        }
        if !Path::new(l0_trim).is_absolute()
            && Path::new(l0_trim)
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(format!("areas.{name}.l0 must not escape repository root"));
        }
    }
    Ok(())
}

/// Merge user and repository `review` config layers.
/// Repository overrides user per-field (`true` enables while keeping user-level `model`/`thinking`,
/// `false` or `{"enabled": false}` disables). Returns `(merged_review, model_source)` where
/// `model_source` is `Some("repo")` or `Some("user")` when an explicit `review.model` is set.
pub fn merge_review(
    user: Option<&Value>,
    repo: Option<&Value>,
) -> (Option<Value>, Option<&'static str>) {
    let user = user.filter(|v| !v.is_null());
    let repo = repo.filter(|v| !v.is_null());
    let has_model = |v: Option<&Value>| {
        v.and_then(Value::as_object)
            .and_then(|m| m.get("model"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
    };
    let model_source = if has_model(repo) {
        Some("repo")
    } else if has_model(user) {
        Some("user")
    } else {
        None
    };
    match (user, repo) {
        (None, None) => (None, None),
        (Some(u), None) => (Some(u.clone()), model_source),
        (None, Some(r)) => (Some(r.clone()), model_source),
        (Some(u), Some(r)) => {
            if r == &json!(false)
                || r.as_object().and_then(|m| m.get("enabled")) == Some(&json!(false))
            {
                return (Some(r.clone()), None);
            }
            let mut merged = match u {
                Value::Object(um) => um.clone(),
                Value::Bool(flag) => {
                    let mut m = serde_json::Map::new();
                    m.insert("enabled".into(), json!(flag));
                    m
                }
                _ => serde_json::Map::new(),
            };
            match r {
                Value::Bool(true) => {
                    merged.insert("enabled".into(), json!(true));
                }
                Value::Object(rm) => {
                    for (k, v) in rm {
                        merged.insert(k.clone(), v.clone());
                    }
                    if !rm.contains_key("enabled") {
                        merged.insert("enabled".into(), json!(true));
                    }
                }
                _ => {}
            }
            (Some(Value::Object(merged)), model_source)
        }
    }
}

pub fn load(top: Option<&Path>) -> Res<Config> {
    let user_file = user_path();
    let user = read_file(&user_file)?;
    let repo_file = top
        .filter(|top| !top.as_os_str().is_empty())
        .map(|top| top.join(".delegate.json"));
    let repo = repo_file.as_deref().map(read_file).transpose()?.flatten();
    let mut sources = vec![];
    let mut ignored = vec![];
    if let Some(user) = &user {
        validate(user, &user_file, false)?;
        crate::source_build::validate(user, &user_file, top)?;
        sources.push("user");
        for key in [
            "worktree",
            "generated",
            "appendOnly",
            "applyVerify",
            "board",
            "mergeAccept",
            "autoMerge",
            "radar",
            "areas",
            "fill",
            "hotspots",
            "designPaths",
            "ownerDrop",
            "lineStats",
            "tables",
        ] {
            if user.get(key).is_some() {
                ignored.push(key);
            }
        }
    }
    if let Some(repo) = &repo {
        validate(repo, repo_file.as_deref().unwrap(), true)?;
        crate::source_build::validate(repo, repo_file.as_deref().unwrap(), top)?;
        sources.push("repo");
    }
    let mut value = repo.clone().unwrap_or(json!({}));
    // Independent maps merge per key, repository overrides user.
    for key in ["tiers", "models", "classModels"] {
        let mut merged = user
            .as_ref()
            .and_then(|u| u[key].as_object().cloned())
            .unwrap_or_default();
        if let Some(repo_map) = value[key].as_object() {
            merged.extend(repo_map.clone());
        }
        if !merged.is_empty() {
            value[key] = Value::Object(merged);
        }
    }
    for key in [
        "thinking",
        "accept",
        "acceptRules",
        "acceptTimeout",
        "evidence",
        "maxRework",
        "sourceBuild",
        "maxActive",
        "maxHeavy",
        "heavyJobs",
        "repoMaxActive",
        "resultChars",
        "acceptBlind",
        "controllerReviewPaths",
        "riskRules",
        "diffCategories",
        "stall",
        "checkIn",
        "agy",
        "measure",
        "measureCpus",
        "disk",
        "briefCheck",
        "scoutFirst",
        "autoCard",
        "cmdOut",
    ] {
        if value.get(key).is_none() {
            if let Some(v) = user.as_ref().and_then(|u| u.get(key)) {
                value[key] = v.clone();
            }
        }
    }
    let auto_card_from_doc = |doc: &Value| -> Option<bool> {
        doc.get("work")
            .and_then(Value::as_object)
            .and_then(|m| m.get("autoCard"))
            .and_then(Value::as_bool)
            .or_else(|| doc.get("autoCard").and_then(Value::as_bool))
    };
    let mut merged_work = user
        .as_ref()
        .and_then(|u| u.get("work"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(repo_work) = repo
        .as_ref()
        .and_then(|r| r.get("work"))
        .and_then(Value::as_object)
    {
        merged_work.extend(repo_work.clone());
    }
    let resolved_auto_card = repo
        .as_ref()
        .and_then(auto_card_from_doc)
        .or_else(|| user.as_ref().and_then(auto_card_from_doc));
    if let Some(flag) = resolved_auto_card {
        value["autoCard"] = json!(flag);
        if !merged_work.is_empty() {
            merged_work.insert("autoCard".into(), json!(flag));
        }
    }
    if !merged_work.is_empty() {
        value["work"] = Value::Object(merged_work);
    }
    let mut env = json!({});
    let mut resources = json!({});
    let mut defaults = json!({});
    let mut standing = json!({});
    let mut origins = json!({"defaults":{},"standing":{}});
    let (merged_review, review_model_source) = merge_review(
        user.as_ref().and_then(|u| u.get("review")),
        repo.as_ref().and_then(|r| r.get("review")),
    );
    if let Some(rv) = merged_review {
        value["review"] = rv;
    }
    if let Some(src) = review_model_source {
        origins["reviewModel"] = json!(src);
    }
    let mut keep = Vec::<Value>::new();
    let mut rules: Vec<Value> = vec![];
    let mut rule_sources = Vec::new();
    for (source, layer) in [("user", &user), ("repo", &repo)] {
        let Some(layer) = layer else { continue };
        if layer.get("resultChars").is_some() {
            origins["resultChars"] = json!(source);
        }
        if layer.get("acceptTimeout").is_some() {
            origins["acceptTimeout"] = json!(source);
        }
        if let Some(map) = layer["defaults"].as_object() {
            for (key, val) in map {
                defaults[key] = val.clone();
                origins["defaults"][key] = json!(source);
            }
        }
        if let Some(v) = layer.get("standing") {
            for (key, val) in standing_object(v).as_object().unwrap() {
                standing[key] = val.clone();
                origins["standing"][key] = json!(source);
            }
        }
        for v in layer["cleanupKeepExecutables"]
            .as_array()
            .into_iter()
            .flatten()
        {
            if !keep.contains(v) {
                keep.push(v.clone());
            }
        }
        if let Some(map) = layer["env"].as_object() {
            env.as_object_mut().unwrap().extend(map.clone());
        }
        if let Some(map) = layer["resources"].as_object() {
            resources.as_object_mut().unwrap().extend(map.clone());
        }
        for rule in layer["agentDeny"].as_array().into_iter().flatten() {
            let position = rules
                .iter()
                .position(|r| r["argv"] == rule["argv"] && b(r, "exact") == b(rule, "exact"));
            if rule["allow"] == json!(true) {
                if let Some(pos) = position {
                    rules.remove(pos);
                    rule_sources.remove(pos);
                }
            } else if let Some(pos) = position {
                rules[pos] = rule.clone();
                rule_sources[pos] = source;
            } else {
                rules.push(rule.clone());
                rule_sources.push(source);
            }
        }
    }
    let mut remote = user
        .as_ref()
        .map(|u| u["remote"].clone())
        .unwrap_or(Value::Null);
    if let Some(v) = repo.as_ref().and_then(|r| r.get("remote")) {
        if v == &json!(false) {
            remote = json!(false);
        } else {
            if !remote.is_object() {
                remote = json!({});
            }
            remote
                .as_object_mut()
                .unwrap()
                .extend(v.as_object().unwrap().clone());
        }
    }
    value["remote"] = crate::remote::effective(&remote);
    value["env"] = env;
    value["resources"] = resources;
    value["agentDeny"] = json!(rules);
    origins["agentDeny"] = json!(["user", "repo"]
        .into_iter()
        .filter(|source| rule_sources.contains(source))
        .collect::<Vec<_>>());
    value["defaults"] = defaults;
    value["standing"] = standing;
    value["cleanupKeepExecutables"] = json!(keep);
    Ok(Config {
        value,
        sources,
        ignored,
        origins,
    })
}

pub fn brief_check_enabled(value: &Value) -> bool {
    value
        .get("briefCheck")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

pub fn scout_first_enabled(value: &Value) -> bool {
    if std::env::var("DELEGATE_SCOUT_FIRST").ok().as_deref() == Some("0") {
        return false;
    }
    value
        .get("scoutFirst")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

/// Explicit `autoCard` setting from `DELEGATE_AUTO_CARD`, `work.autoCard`, or top-level `autoCard`.
/// Returns `Some(true|false)` when explicitly configured, or `None` when unset.
pub fn auto_card_configured(value: &Value) -> Option<bool> {
    if let Ok(raw) = std::env::var("DELEGATE_AUTO_CARD") {
        match raw.trim().to_ascii_lowercase().as_str() {
            "0" | "false" | "no" | "off" => return Some(false),
            "1" | "true" | "yes" | "on" => return Some(true),
            _ => {}
        }
    }
    if let Some(v) = value
        .get("work")
        .and_then(Value::as_object)
        .and_then(|m| m.get("autoCard"))
        .and_then(Value::as_bool)
    {
        return Some(v);
    }
    value.get("autoCard").and_then(Value::as_bool)
}

pub fn capacity(value: &Value, key: &str, name: &str, default: u64) -> Res<u64> {
    number(name, value[key].as_u64().unwrap_or(default))
}

pub fn explicit_max_heavy(value: &Value) -> Res<Option<usize>> {
    let env_raw = setting("MAX_HEAVY", "");
    if !env_raw.is_empty() {
        let parsed = number("MAX_HEAVY", 0)?;
        return Ok(Some(parsed as usize));
    }
    if let Some(n) = value.get("maxHeavy").and_then(Value::as_u64) {
        return Ok(Some(n as usize));
    }
    Ok(None)
}

pub fn explicit_heavy_jobs(value: &Value) -> Res<Option<usize>> {
    let env_raw = setting("HEAVY_JOBS", "");
    if !env_raw.is_empty() {
        if !env_raw.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!(
                "DELEGATE_HEAVY_JOBS must be a positive integer, got {env_raw:?}"
            ));
        }
        let parsed = env_raw
            .parse::<usize>()
            .map_err(|e| format!("DELEGATE_HEAVY_JOBS: {e}"))?;
        if parsed == 0 {
            return Err("DELEGATE_HEAVY_JOBS must be a positive integer (>= 1)".into());
        }
        return Ok(Some(parsed));
    }
    if let Some(n) = value.get("heavyJobs").and_then(Value::as_u64) {
        if n == 0 {
            return Err("heavyJobs must be a positive integer (>= 1)".into());
        }
        return Ok(Some(n as usize));
    }
    Ok(None)
}

pub fn capacities(value: &Value) -> Res<Value> {
    let plan = crate::lane::local_plan_for_config(value)?;
    let mut out = json!({
        "maxActive": capacity(value, "maxActive", "MAX_ACTIVE", 32)?,
        "maxHeavy": plan.max_heavy,
        "repoMaxActive": capacity(value, "repoMaxActive", "REPO_MAX_ACTIVE", 0)?,
    });
    if plan.heavy_jobs_explicit {
        out["heavyJobs"] = json!(plan.heavy_jobs);
    }
    Ok(out)
}

pub fn context_capacity(run: Option<&Path>) -> Res<Value> {
    let run = run
        .map(Path::to_path_buf)
        .or_else(|| std::env::var_os("DELEGATE_RUN_DIR").map(PathBuf::from));
    if let Some(run) = run {
        let meta = json(run.join("meta.json"));
        if meta["configCapacity"].is_object() {
            return Ok(meta["configCapacity"].clone());
        }
        let source = s(&meta["worktree"], "source");
        let top = if source.is_empty() {
            s(&meta, "top")
        } else {
            source
        };
        return Ok(load(Some(Path::new(top)))?.value);
    }
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    Ok(load(git_top(&cwd).as_deref())?.value)
}

/// A tier is a model pattern, or rules ending in a plain model that always matches:
/// `[{"model": "...", "days": "mon-fri", "hours": "09:00-12:00,14:00-18:00"}, "fallback"]` (local time);
/// A rule's `maxActive` queues at its model ceiling; only overflow=next tries later rules.
fn validate_tier(tier: &str, value: &Value) -> Result<(), String> {
    let model = |m: &Value| {
        m.as_str()
            .is_some_and(|m| !m.is_empty() && !m.contains('\0'))
    };
    if let Some(m) = value.as_str() {
        if !m.is_empty() {
            crate::models::validate_model(m)?;
        }
    }
    if value.is_string() {
        return if model(value) || value.as_str() == Some("") {
            Ok(())
        } else {
            Err(format!(
                "tiers.{tier} must be a Pi model pattern string (alias or provider/id)"
            ))
        };
    }
    let rules = value
        .as_array()
        .ok_or_else(|| format!("tiers.{tier} must be a Pi model pattern string or a rule list"))?;
    if !rules.last().is_some_and(model) {
        return Err(format!(
            "tiers.{tier}: a rule list ends with a plain model string used outside every window"
        ));
    }
    for (index, rule) in rules.iter().enumerate() {
        let id = rule.as_str().unwrap_or_else(|| s(rule, "model"));
        crate::models::validate_model(id)?;
        if let Some(level) = rule.get("thinking") {
            crate::models::validate_thinking(
                level.as_str().ok_or("rule thinking must be a string")?,
            )?;
        }
        if rule.is_string() {
            if !model(rule) || index + 1 != rules.len() {
                return Err(format!(
                    "tiers.{tier}[{index}]: only the last rule may be a plain model string"
                ));
            }
            continue;
        }
        let field = |key: &str, valid: &dyn Fn(&str) -> bool| match &rule[key] {
            Value::Null => true,
            value => value.as_str().is_some_and(valid),
        };
        if !model(&rule["model"])
            || rule.as_object().is_none_or(|o| {
                o.keys().any(|k| {
                    ![
                        "model",
                        "thinking",
                        "days",
                        "hours",
                        "maxActive",
                        "overflow",
                    ]
                    .contains(&k.as_str())
                })
            })
            || (rule["days"].is_null()
                && rule["hours"].is_null()
                && rule["maxActive"].is_null()
                && rule["thinking"].is_null())
            || !(rule["maxActive"].is_null() || rule["maxActive"].as_u64().is_some_and(|n| n > 0))
            || rule.get("overflow").is_some_and(|value| {
                value
                    .as_str()
                    .is_none_or(|v| !["next", "queue"].contains(&v))
            })
            || !field("days", &|d| crate::agents::parse_days(d).is_some())
            || !field("hours", &|h| crate::agents::parse_windows(h).is_some())
        {
            return Err(format!(
                "tiers.{tier}[{index}] must be {{\"model\": \"alias or provider/id\", \"days\": \"mon-fri\", \"hours\": \"09:00-12:00,14:00-18:00\", \"maxActive\": 5}} with at least one of thinking, days, hours, maxActive (local time; hours end exclusive and may wrap midnight; maxActive a positive integer counting runs on this machine; overflow next|queue, default queue)"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_agy_agent_accepts_valid_and_rejects_bad_values() {
        let p = Path::new("config.json");
        assert!(validate(&json!({}), p, false).is_ok());
        assert!(validate(&json!({"agy": {}}), p, false).is_ok());
        assert!(validate(&json!({"agy": {"agent": "aia"}}), p, false).is_ok());
        for bad in [
            json!({"agy": "aia"}),
            json!({"agy": {"extra": "x"}}),
            json!({"agy": {"agent": 1}}),
            json!({"agy": {"agent": ""}}),
            json!({"agy": {"agent": "a b"}}),
            json!({"agy": {"agent": "a\nb"}}),
        ] {
            let err = validate(&bad, p, false).unwrap_err();
            assert!(err.contains("agy"), "expected agy error, got {err}");
        }
    }

    #[test]
    fn validate_agy_auto_switch_user_only_and_defaults() {
        let user_p = Path::new("config.json");
        let repo_p = Path::new(".delegate.json");

        let def = parse_agy_auto_switch(None);
        assert_eq!(def.five_hour_min_pct, 30.0);
        assert_eq!(def.weekly_min_pct, 30.0);
        assert_eq!(def.refresh_minutes, 15);
        assert_eq!(def.per_run_reserve_pct, 5.0);

        let valid = json!({
            "agy": {
                "agent": "aia",
                "autoSwitch": {
                    "fiveHourMinPct": 35,
                    "weeklyMinPct": 25,
                    "refreshMinutes": 20,
                    "perRunReservePct": 7.5
                }
            }
        });
        assert!(validate(&valid, user_p, false).is_ok());
        let parsed = parse_agy_auto_switch(Some(&valid["agy"]["autoSwitch"]));
        assert_eq!(parsed.five_hour_min_pct, 35.0);
        assert_eq!(parsed.weekly_min_pct, 25.0);
        assert_eq!(parsed.refresh_minutes, 20);
        assert_eq!(parsed.per_run_reserve_pct, 7.5);

        // Repo `.delegate.json` MUST reject `agy.autoSwitch`.
        let repo_err = validate(&valid, repo_p, true).unwrap_err();
        assert!(
            repo_err.contains("autoSwitch") && repo_err.contains("user config"),
            "unexpected repo error: {repo_err}"
        );

        // `agy.autoSwitch.enabled` was removed in favor of `delegate agy account use auto`.
        let en_err = validate(&json!({"agy": {"autoSwitch": {"enabled": true}}}), user_p, false).unwrap_err();
        assert!(en_err.contains("use auto"), "expected use auto hint, got {en_err}");

        for bad in [
            json!({"agy": {"autoSwitch": true}}),
            json!({"agy": {"autoSwitch": {"unknown": 1}}}),
            json!({"agy": {"autoSwitch": {"enabled": false}}}),
            json!({"agy": {"autoSwitch": {"fiveHourMinPct": -1}}}),
            json!({"agy": {"autoSwitch": {"fiveHourMinPct": 101}}}),
            json!({"agy": {"autoSwitch": {"weeklyMinPct": "30"}}}),
            json!({"agy": {"autoSwitch": {"refreshMinutes": 0}}}),
            json!({"agy": {"autoSwitch": {"refreshMinutes": 1441}}}),
            json!({"agy": {"autoSwitch": {"perRunReservePct": -5}}}),
            json!({"agy": {"autoSwitch": {"perRunReservePct": 120}}}),
        ] {
            let err = validate(&bad, user_p, false).unwrap_err();
            assert!(err.contains("autoSwitch"), "expected autoSwitch error, got {err}");
        }
    }

    #[test]
    fn validate_areas_config_accepts_valid_and_rejects_bad_entries() {
        let p = Path::new(".delegate.json");
        assert!(validate(
            &json!({
                "areas": {
                    "delegate": {"paths": ["crates/delegate/", "skills/delegate/"], "l0": ".local/notes/areas/delegate.l0.md"},
                    "tui": {"prefix": "crates/delegate-tui/", "l0": ".local/notes/areas/tui.l0.md"}
                }
            }),
            p,
            true
        )
        .is_ok());
        for bad in [
            json!({"areas": []}),
            json!({"areas": {"bad/name": {"paths": ["a/"], "l0": "x.md"}}}),
            json!({"areas": {"a": {"paths": [], "l0": "x.md"}}}),
            json!({"areas": {"a": {"paths": ["a/"], "l0": ""}}}),
            json!({"areas": {"a": {"paths": ["a/"], "l0": "../escape.md"}}}),
            json!({"areas": {"a": {"paths": ["a/"], "l0": "x.md", "extra": 1}}}),
        ] {
            let err = validate(&bad, p, true).unwrap_err();
            assert!(err.contains("areas"), "expected areas error, got {err}");
        }
    }

    #[test]
    fn merge_review_preserves_precedence_and_boolean_shorthand() {
        // Repo true alone: stays true, no explicit model source (uses review tier).
        let (v, src) = merge_review(None, Some(&json!(true)));
        assert_eq!(v, Some(json!(true)));
        assert_eq!(src, None);

        // User specifies model, repo enables with `true`: user model is preserved.
        let (v, src) = merge_review(
            Some(&json!({"enabled": true, "model": "hydrogen", "thinking": "high"})),
            Some(&json!(true)),
        );
        let merged = v.unwrap();
        assert_eq!(merged["enabled"], json!(true));
        assert_eq!(merged["model"], json!("hydrogen"));
        assert_eq!(merged["thinking"], json!("high"));
        assert_eq!(src, Some("user"));

        // Repo overrides user model.
        let (v, src) = merge_review(
            Some(&json!({"enabled": true, "model": "hydrogen", "thinking": "high"})),
            Some(&json!({"enabled": true, "model": "sonnet", "thinking": "medium"})),
        );
        let merged = v.unwrap();
        assert_eq!(merged["model"], json!("sonnet"));
        assert_eq!(merged["thinking"], json!("medium"));
        assert_eq!(src, Some("repo"));

        // Repo false disables user-enabled review.
        let (v, src) = merge_review(
            Some(&json!({"enabled": true, "model": "hydrogen"})),
            Some(&json!(false)),
        );
        assert_eq!(v, Some(json!(false)));
        assert_eq!(src, None);
    }

    #[test]
    fn validate_fill_and_hotspots_config() {
        let p = Path::new(".delegate.json");
        assert!(validate(
            &json!({
                "fill": {"target": 6, "maxInfraDocsShare": 0.3},
                "hotspots": ["README.md", "xtask/size-baseline.txt"]
            }),
            p,
            true
        )
        .is_ok());
        assert!(validate(&json!({"fill": {"target": 0}}), p, true).is_ok());
        assert!(parse_fill_config(Some(&json!({"target": 0}))).is_none());
        let parsed = parse_fill_config(Some(&json!({"target": 6}))).unwrap();
        assert_eq!(parsed.target, 6);
        assert!((parsed.max_infra_docs_share - 0.3).abs() < 1e-9);

        for bad in [
            json!({"fill": 6}),
            json!({"fill": {}}),
            json!({"fill": {"target": -1}}),
            json!({"fill": {"target": 6, "maxInfraDocsShare": 1.5}}),
            json!({"fill": {"target": 6, "maxInfraDocsShare": -0.1}}),
            json!({"fill": {"target": 6, "extra": true}}),
        ] {
            let err = validate(&bad, p, true).unwrap_err();
            assert!(err.contains("fill"), "expected fill error, got {err}");
        }
        for bad in [
            json!({"hotspots": "README.md"}),
            json!({"hotspots": [""]}),
            json!({"hotspots": ["./"]}),
            json!({"hotspots": [123]}),
        ] {
            let err = validate(&bad, p, true).unwrap_err();
            assert!(
                err.contains("hotspots"),
                "expected hotspots error, got {err}"
            );
        }
    }

    #[test]
    fn validate_brief_check_config() {
        let p = Path::new(".delegate.json");
        assert!(validate(&json!({"briefCheck": false}), p, true).is_ok());
        assert!(validate(&json!({"briefCheck": true}), p, false).is_ok());
        assert!(brief_check_enabled(&json!({})));
        assert!(brief_check_enabled(&json!({"briefCheck": true})));
        assert!(!brief_check_enabled(&json!({"briefCheck": false})));
        for bad in [
            json!({"briefCheck": "false"}),
            json!({"briefCheck": 0}),
            json!({"briefCheck": null}),
        ] {
            let err = validate(&bad, p, true).unwrap_err();
            assert!(
                err.contains("briefCheck"),
                "expected briefCheck error, got {err}"
            );
        }
    }

    #[test]
    fn validate_auto_card_and_work_config() {
        let p = Path::new(".delegate.json");
        assert!(validate(&json!({"autoCard": true}), p, true).is_ok());
        assert!(validate(&json!({"autoCard": false}), p, false).is_ok());
        assert!(validate(&json!({"work": {"autoCard": true}}), p, true).is_ok());
        assert!(validate(&json!({"work": {"autoCard": false}}), p, false).is_ok());
        assert!(validate(&json!({"work": null}), p, true).is_ok());

        // Without DELEGATE_AUTO_CARD env, checks work.autoCard then top-level autoCard.
        if std::env::var_os("DELEGATE_AUTO_CARD").is_none() {
            assert_eq!(auto_card_configured(&json!({})), None);
            assert_eq!(auto_card_configured(&json!({"autoCard": true})), Some(true));
            assert_eq!(auto_card_configured(&json!({"autoCard": false})), Some(false));
            assert_eq!(
                auto_card_configured(&json!({"work": {"autoCard": true}})),
                Some(true)
            );
            assert_eq!(
                auto_card_configured(&json!({"autoCard": true, "work": {"autoCard": false}})),
                Some(false)
            );
        }

        for bad in [
            json!({"autoCard": "true"}),
            json!({"autoCard": 1}),
            json!({"work": true}),
            json!({"work": {"autoCard": "yes"}}),
            json!({"work": {"unknownField": true}}),
        ] {
            assert!(
                validate(&bad, p, true).is_err(),
                "expected error for invalid autoCard/work config: {bad}"
            );
        }
    }

    #[test]
    fn validate_tables_repo_only_and_user_level_ignored() {
        let p = Path::new(".delegate.json");
        let valid_repo = json!({
            "tables": [
                {
                    "id": "gpu-queue",
                    "title": "GPU 训练队列",
                    "snapshotPath": ".local/run/training-queue-state.json",
                    "hook": "high"
                }
            ]
        });
        assert!(validate(&valid_repo, p, true).is_ok());
        // User config does not fail validation; load() ignores repo-only `tables` with notice.
        assert!(validate(&valid_repo, Path::new("config.json"), false).is_ok());
        let bad_repo = json!({"tables": [{"id": "BAD ID", "title": "x", "snapshotPath": "a.json"}]});
        assert!(validate(&bad_repo, p, true).is_err());
    }
}
