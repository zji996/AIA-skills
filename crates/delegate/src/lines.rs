//! Deterministic git line-change statistics across registered repositories (`delegate lines`).
//! Zero model calls; cached per `(repo HEAD, exclude rules, covered window)` in `<state>/line-stats-cache.json`.
use crate::common::*;
use crate::review;
use crate::usage::{self, TokenCounts};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;

#[cfg_attr(not(test), allow(dead_code))]
pub const DEFAULT_EXCLUDE_GLOBS: &[&str] = &[
    "**/*.lock",
    "**/Cargo.lock",
    "**/pnpm-lock.yaml",
    "**/package-lock.json",
    "**/yarn.lock",
    "**/uv.lock",
    "**/generated/**",
    "**/gen/**",
    "**/dist/**",
    "**/build/**",
    "**/target/**",
    "**/*.min.js",
    "**/__snapshots__/**",
    "**/*.snap",
    "**/*.golden.md",
];

#[cfg(test)]
const TEST_GLOBS: &[&str] = &[
    "tests/**",
    "**/tests/**",
    "**/*_test.rs",
    "**/*_tests.rs",
    "**/*.test.ts",
    "**/*.test.tsx",
    "**/*.spec.ts",
    "**/test_*.py",
];

const DAY_SECS: i64 = 86_400;
const SEVEN_DAYS_SECS: i64 = 7 * DAY_SECS;
const CACHE_VERSION: u64 = 5;
const MAX_DAILY_TOTAL_POINTS: usize = 90;
const MINUS_SIGN: char = '\u{2212}'; // U+2212 '−'
pub(crate) const RATCHET_PROD_LINE_LIMIT: u64 = 1_500;
pub(crate) const MONOLITH_PROD_LINE_LIMIT: u64 = 2_500;
const TOP_MONOLITHS_LIMIT: usize = 10;
const TOP_HOTSPOTS_LIMIT: usize = 5;
const MAX_CACHED_RECENT_TOUCHES: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineCategory {
    Code,
    Test,
    Docs,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LineCounts {
    pub added: u64,
    pub deleted: u64,
}

impl LineCounts {
    pub fn churn(self) -> u64 {
        self.added.saturating_add(self.deleted)
    }

    pub fn add(&mut self, other: Self) {
        self.added = self.added.saturating_add(other.added);
        self.deleted = self.deleted.saturating_add(other.deleted);
    }

    pub fn to_json(self) -> Value {
        json!({
            "added": self.added,
            "deleted": self.deleted,
            "churn": self.churn(),
        })
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CategoryCounts {
    pub delegated: LineCounts,
    pub other: LineCounts,
}

impl CategoryCounts {
    pub fn total(self) -> LineCounts {
        LineCounts {
            added: self.delegated.added.saturating_add(self.other.added),
            deleted: self.delegated.deleted.saturating_add(self.other.deleted),
        }
    }

    pub fn add(&mut self, other: Self) {
        self.delegated.add(other.delegated);
        self.other.add(other.other);
    }

    pub fn to_json(self) -> Value {
        json!({
            "total": self.total().to_json(),
            "delegated": self.delegated.to_json(),
            "other": self.other.to_json(),
        })
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Breakdown {
    pub code: CategoryCounts,
    pub test: CategoryCounts,
    pub docs: CategoryCounts,
}

impl Breakdown {
    pub fn total(self) -> LineCounts {
        let mut t = self.code.total();
        t.add(self.test.total());
        t.add(self.docs.total());
        t
    }

    pub fn delegated(self) -> LineCounts {
        let mut t = self.code.delegated;
        t.add(self.test.delegated);
        t.add(self.docs.delegated);
        t
    }

    pub fn other(self) -> LineCounts {
        let mut t = self.code.other;
        t.add(self.test.other);
        t.add(self.docs.other);
        t
    }

    pub fn add(&mut self, other: Self) {
        self.code.add(other.code);
        self.test.add(other.test);
        self.docs.add(other.docs);
    }

    pub fn by_category_json(self) -> Value {
        json!({
            "code": self.code.to_json(),
            "test": self.test.to_json(),
            "docs": self.docs.to_json(),
        })
    }

    pub fn by_attribution_json(self) -> Value {
        json!({
            "delegated": self.delegated().to_json(),
            "other": self.other().to_json(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CommitStat {
    ct: i64,
    runs: Vec<String>,
    code: LineCounts,
    test: LineCounts,
    docs: LineCounts,
}

impl CommitStat {
    fn is_delegated(&self) -> bool {
        !self.runs.is_empty()
    }

    fn total(&self) -> LineCounts {
        let mut t = self.code;
        t.add(self.test);
        t.add(self.docs);
        t
    }

    fn to_json(&self) -> Value {
        json!({
            "ct": self.ct,
            "runs": self.runs,
            "code": [self.code.added, self.code.deleted],
            "test": [self.test.added, self.test.deleted],
            "docs": [self.docs.added, self.docs.deleted],
        })
    }

    fn from_json(v: &Value) -> Option<Self> {
        let ct = v.get("ct")?.as_i64()?;
        let runs = v
            .get("runs")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let pair = |key: &str| -> Option<LineCounts> {
            let a = v.get(key)?.as_array()?;
            if a.len() != 2 {
                return None;
            }
            Some(LineCounts {
                added: a[0].as_u64()?,
                deleted: a[1].as_u64()?,
            })
        };
        Some(Self {
            ct,
            runs,
            code: pair("code")?,
            test: pair("test")?,
            docs: pair("docs")?,
        })
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TotalLineCounts {
    pub code: u64,
    pub prod_code: u64,
    pub test: u64,
    pub docs: u64,
}

impl TotalLineCounts {
    pub fn total(self) -> u64 {
        self.code
            .saturating_add(self.test)
            .saturating_add(self.docs)
    }

    pub fn add(&mut self, other: Self) {
        self.code = self.code.saturating_add(other.code);
        self.prod_code = self.prod_code.saturating_add(other.prod_code);
        self.test = self.test.saturating_add(other.test);
        self.docs = self.docs.saturating_add(other.docs);
    }

    pub fn to_json(self) -> Value {
        json!({
            "total": self.total(),
            "code": self.code,
            "prodCode": self.prod_code,
            "test": self.test,
            "docs": self.docs,
        })
    }

    pub fn from_json(v: &Value) -> Option<Self> {
        let code = v.get("code")?.as_u64()?;
        Some(Self {
            code,
            prod_code: v.get("prodCode").and_then(Value::as_u64).unwrap_or(code),
            test: v.get("test")?.as_u64()?,
            docs: v.get("docs")?.as_u64()?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DailyTotalPoint {
    date: String,
    head: String,
    counts: TotalLineCounts,
}

impl DailyTotalPoint {
    fn to_json(&self) -> Value {
        json!({
            "date": self.date,
            "head": self.head,
            "code": self.counts.code,
            "prodCode": self.counts.prod_code,
            "test": self.counts.test,
            "docs": self.counts.docs,
        })
    }

    fn from_json(v: &Value) -> Option<Self> {
        let date = v.get("date")?.as_str()?.to_string();
        if date.is_empty() {
            return None;
        }
        let head = v
            .get("head")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let counts = TotalLineCounts::from_json(v)?;
        Some(Self { date, head, counts })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProdLinesConfig {
    pub prod_include: Vec<String>,
    pub prod_exclude: Vec<String>,
    pub prod_command: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoLineStatsConfig {
    pub exclude: Vec<String>,
    pub prod: ProdLinesConfig,
}

fn upsert_daily_total(
    points: &mut Vec<DailyTotalPoint>,
    date: String,
    head: String,
    counts: TotalLineCounts,
) {
    if let Some(existing) = points.iter_mut().find(|p| p.date == date) {
        existing.head = head;
        existing.counts = counts;
    } else {
        points.push(DailyTotalPoint { date, head, counts });
        points.sort_by(|a, b| a.date.cmp(&b.date));
    }
    if points.len() > MAX_DAILY_TOTAL_POINTS {
        let drop_n = points.len() - MAX_DAILY_TOTAL_POINTS;
        points.drain(0..drop_n);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileLineEntry {
    pub path: String,
    pub prod_lines: u64,
}

impl FileLineEntry {
    fn to_json(&self) -> Value {
        json!({
            "path": self.path,
            "prodLines": self.prod_lines,
        })
    }

    fn from_json(v: &Value) -> Option<Self> {
        Some(Self {
            path: v.get("path")?.as_str()?.to_string(),
            prod_lines: v.get("prodLines")?.as_u64()?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotspotEntry {
    pub path: String,
    pub prod_lines: u64,
    pub recent_commits: u32,
    pub score: u64,
}

impl HotspotEntry {
    fn to_json(&self) -> Value {
        json!({
            "path": self.path,
            "prodLines": self.prod_lines,
            "recentCommits": self.recent_commits,
            "score": self.score,
        })
    }

    fn from_json(v: &Value) -> Option<Self> {
        let prod_lines = v.get("prodLines")?.as_u64()?;
        let recent_commits = v.get("recentCommits")?.as_u64()? as u32;
        let score = v
            .get("score")
            .and_then(Value::as_u64)
            .unwrap_or_else(|| prod_lines.saturating_mul(u64::from(recent_commits)));
        Some(Self {
            path: v.get("path")?.as_str()?.to_string(),
            prod_lines,
            recent_commits,
            score,
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoHealthStats {
    pub over_1500_count: u64,
    pub over_2500_count: u64,
    pub top_monoliths: Vec<FileLineEntry>,
    pub top_hotspots: Vec<HotspotEntry>,
}

impl RepoHealthStats {
    fn to_json(&self) -> Value {
        json!({
            "over1500Count": self.over_1500_count,
            "over2500Count": self.over_2500_count,
            "topMonoliths": self.top_monoliths.iter().map(FileLineEntry::to_json).collect::<Vec<_>>(),
            "topHotspots": self.top_hotspots.iter().map(HotspotEntry::to_json).collect::<Vec<_>>(),
        })
    }

    fn from_json(v: &Value) -> Self {
        Self {
            over_1500_count: v.get("over1500Count").and_then(Value::as_u64).unwrap_or(0),
            over_2500_count: v.get("over2500Count").and_then(Value::as_u64).unwrap_or(0),
            top_monoliths: v
                .get("topMonoliths")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(FileLineEntry::from_json).collect())
                .unwrap_or_default(),
            top_hotspots: v
                .get("topHotspots")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(HotspotEntry::from_json).collect())
                .unwrap_or_default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubsystemDelta {
    pub subsystem: String,
    pub net_lines: i64,
    pub added: u64,
    pub deleted: u64,
}

impl SubsystemDelta {
    fn to_json(&self) -> Value {
        json!({
            "subsystem": self.subsystem,
            "netLines": self.net_lines,
            "added": self.added,
            "deleted": self.deleted,
        })
    }
}

#[derive(Debug, Clone, Default)]
struct RepoProdScan {
    over_1500_count: u64,
    over_2500_count: u64,
    prod_files: Vec<(String, u64)>,
}

impl RepoProdScan {
    fn record(&mut self, path: &str, prod_lines: u64) {
        if prod_lines == 0 {
            return;
        }
        if prod_lines > RATCHET_PROD_LINE_LIMIT {
            self.over_1500_count = self.over_1500_count.saturating_add(1);
        }
        if prod_lines > MONOLITH_PROD_LINE_LIMIT {
            self.over_2500_count = self.over_2500_count.saturating_add(1);
        }
        self.prod_files.push((path.to_string(), prod_lines));
    }

    fn into_health(self, recent_touches: &BTreeMap<String, u32>) -> RepoHealthStats {
        let mut top_monoliths: Vec<FileLineEntry> = self
            .prod_files
            .iter()
            .filter(|(_, lines)| *lines > RATCHET_PROD_LINE_LIMIT)
            .map(|(path, lines)| FileLineEntry {
                path: path.clone(),
                prod_lines: *lines,
            })
            .collect();
        top_monoliths.sort_by(|a, b| {
            b.prod_lines
                .cmp(&a.prod_lines)
                .then_with(|| a.path.cmp(&b.path))
        });
        top_monoliths.truncate(TOP_MONOLITHS_LIMIT);

        let mut top_hotspots: Vec<HotspotEntry> = self
            .prod_files
            .iter()
            .filter_map(|(path, prod_lines)| {
                let prod_lines = *prod_lines;
                let commits = recent_touches.get(path).copied().unwrap_or(0);
                if commits == 0 || prod_lines == 0 {
                    return None;
                }
                Some(HotspotEntry {
                    path: path.clone(),
                    prod_lines,
                    recent_commits: commits,
                    score: prod_lines.saturating_mul(u64::from(commits)),
                })
            })
            .collect();
        top_hotspots.sort_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then_with(|| b.prod_lines.cmp(&a.prod_lines))
                .then_with(|| a.path.cmp(&b.path))
        });
        top_hotspots.truncate(TOP_HOTSPOTS_LIMIT);

        RepoHealthStats {
            over_1500_count: self.over_1500_count,
            over_2500_count: self.over_2500_count,
            top_monoliths,
            top_hotspots,
        }
    }
}

#[derive(Debug, Clone)]
struct RepoCacheEntry {
    head: String,
    exclude_rules: Vec<String>,
    prod_config: ProdLinesConfig,
    covered_since: i64,
    commits: Vec<CommitStat>,
    recent_touches_7d: BTreeMap<String, u32>,
    total_lines: TotalLineCounts,
    daily_totals: Vec<DailyTotalPoint>,
    health: RepoHealthStats,
}

impl RepoCacheEntry {
    fn to_json(&self) -> Value {
        let mut touches_obj = Map::new();
        for (k, &v) in &self.recent_touches_7d {
            touches_obj.insert(k.clone(), json!(v));
        }
        json!({
            "head": self.head,
            "excludeRules": self.exclude_rules,
            "prodInclude": self.prod_config.prod_include,
            "prodExclude": self.prod_config.prod_exclude,
            "prodCommand": self.prod_config.prod_command,
            "coveredSince": self.covered_since,
            "commits": self.commits.iter().map(CommitStat::to_json).collect::<Vec<_>>(),
            "recentTouches7d": Value::Object(touches_obj),
            "totalLines": self.total_lines.to_json(),
            "dailyTotals": self.daily_totals.iter().map(DailyTotalPoint::to_json).collect::<Vec<_>>(),
            "health": self.health.to_json(),
        })
    }

    fn from_json(v: &Value) -> Option<Self> {
        let head = v.get("head")?.as_str()?.to_string();
        let read_str_list = |key: &str| -> Vec<String> {
            v.get(key)
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default()
        };
        let exclude_rules = read_str_list("excludeRules");
        let prod_config = ProdLinesConfig {
            prod_include: read_str_list("prodInclude"),
            prod_exclude: read_str_list("prodExclude"),
            prod_command: v
                .get("prodCommand")
                .and_then(Value::as_str)
                .map(str::to_string),
        };
        let covered_since = v.get("coveredSince")?.as_i64()?;
        let commits = v
            .get("commits")?
            .as_array()?
            .iter()
            .filter_map(CommitStat::from_json)
            .collect();
        let recent_touches_7d = v
            .get("recentTouches7d")
            .and_then(Value::as_object)
            .map(|m| {
                m.iter()
                    .filter_map(|(k, val)| val.as_u64().map(|n| (k.clone(), n as u32)))
                    .collect()
            })
            .unwrap_or_default();
        let total_lines = TotalLineCounts::from_json(v.get("totalLines")?)?;
        let daily_totals = v
            .get("dailyTotals")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(DailyTotalPoint::from_json).collect())
            .unwrap_or_default();
        let health = v
            .get("health")
            .map(RepoHealthStats::from_json)
            .unwrap_or_default();
        Some(Self {
            head,
            exclude_rules,
            prod_config,
            covered_since,
            commits,
            recent_touches_7d,
            total_lines,
            daily_totals,
            health,
        })
    }
}

fn validate_glob_list_field(field_path: &str, value: Option<&Value>) -> Res<()> {
    let Some(v) = value else {
        return Ok(());
    };
    if v.is_null() {
        return Ok(());
    }
    let Some(arr) = v.as_array() else {
        return Err(format!("{field_path} must be a list of non-empty glob strings"));
    };
    for (idx, item) in arr.iter().enumerate() {
        let Some(raw) = item.as_str() else {
            return Err(format!("{field_path}[{idx}] must be a string"));
        };
        if raw.contains('\0') {
            return Err(format!("{field_path}[{idx}] must not contain NUL"));
        }
        let trimmed = raw.trim();
        let pattern = trimmed.strip_prefix('!').unwrap_or(trimmed).trim();
        if pattern.is_empty() {
            return Err(format!(
                "{field_path}[{idx}] ({raw:?}) has an empty glob pattern"
            ));
        }
    }
    Ok(())
}

fn validate_command_field(field_path: &str, value: Option<&Value>) -> Res<()> {
    let Some(v) = value else {
        return Ok(());
    };
    if v.is_null() {
        return Ok(());
    }
    let Some(raw) = v.as_str() else {
        return Err(format!("{field_path} must be a non-empty command string"));
    };
    if raw.contains('\0') {
        return Err(format!("{field_path} must not contain NUL"));
    }
    if raw.trim().is_empty() {
        return Err(format!("{field_path} must be a non-empty command string"));
    }
    Ok(())
}

fn extract_trimmed_str_list(obj: &Map<String, Value>, key: &str) -> Vec<String> {
    obj.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn extract_trimmed_command(obj: &Map<String, Value>, key: &str) -> Option<String> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Validate repository-only `lineStats` config:
/// `{"exclude": [...], "prodInclude": [...], "prodExclude": [...], "prodCommand": "..."}`.
/// Fails closed and names the invalid field.
pub fn validate_line_stats_config(value: Option<&Value>) -> Res<()> {
    let Some(v) = value else {
        return Ok(());
    };
    if v.is_null() {
        return Ok(());
    }
    let Some(obj) = v.as_object() else {
        return Err(
            "lineStats must be an object {\"exclude\": [...], \"prodInclude\": [...], \"prodExclude\": [...], \"prodCommand\": \"...\"}"
                .into(),
        );
    };
    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "exclude" | "prodInclude" | "prodExclude" | "prodCommand"
        ) {
            return Err(format!(
                "lineStats: unknown field '{key}' (allowed: exclude, prodInclude, prodExclude, prodCommand)"
            ));
        }
    }
    validate_glob_list_field("lineStats.exclude", obj.get("exclude"))?;
    validate_glob_list_field("lineStats.prodInclude", obj.get("prodInclude"))?;
    validate_glob_list_field("lineStats.prodExclude", obj.get("prodExclude"))?;
    validate_command_field("lineStats.prodCommand", obj.get("prodCommand"))?;
    Ok(())
}

/// Load optional `size.prodInclude` / `size.prodExclude` / `size.prodCommand` from
/// `<repo>/.iteration-speed.json`. Unknown sibling keys are ignored; invalid types on those
/// known fields fail closed.
fn load_iteration_speed_prod_config(repo: &Path) -> Res<ProdLinesConfig> {
    let cfg_path = repo.join(".iteration-speed.json");
    let Ok(raw) = fs::read_to_string(&cfg_path) else {
        return Ok(ProdLinesConfig::default());
    };
    let Ok(doc) = serde_json::from_str::<Value>(&raw) else {
        return Ok(ProdLinesConfig::default());
    };
    let Some(size_obj) = doc.get("size").and_then(Value::as_object) else {
        return Ok(ProdLinesConfig::default());
    };
    validate_glob_list_field("size.prodInclude", size_obj.get("prodInclude"))
        .map_err(|e| format!("{}: {e}", cfg_path.display()))?;
    validate_glob_list_field("size.prodExclude", size_obj.get("prodExclude"))
        .map_err(|e| format!("{}: {e}", cfg_path.display()))?;
    validate_command_field("size.prodCommand", size_obj.get("prodCommand"))
        .map_err(|e| format!("{}: {e}", cfg_path.display()))?;
    Ok(ProdLinesConfig {
        prod_include: extract_trimmed_str_list(size_obj, "prodInclude"),
        prod_exclude: extract_trimmed_str_list(size_obj, "prodExclude"),
        prod_command: extract_trimmed_command(size_obj, "prodCommand"),
    })
}

/// Load and validate `lineStats` from `<repo>/.delegate.json` merged with optional prod口径
/// overrides from `<repo>/.iteration-speed.json` (`size.prodInclude` / `size.prodExclude` /
/// `size.prodCommand`). Repository `.delegate.json` takes precedence per field when set.
pub fn load_repo_line_stats_config(repo: &Path) -> Res<RepoLineStatsConfig> {
    let mut cfg = RepoLineStatsConfig::default();
    let cfg_path = repo.join(".delegate.json");
    if let Some(doc) = crate::config::read_file(&cfg_path)? {
        validate_line_stats_config(doc.get("lineStats"))
            .map_err(|e| format!("{}: {e}", cfg_path.display()))?;
        if let Some(obj) = doc.get("lineStats").and_then(Value::as_object) {
            cfg.exclude = extract_trimmed_str_list(obj, "exclude");
            cfg.prod.prod_include = extract_trimmed_str_list(obj, "prodInclude");
            cfg.prod.prod_exclude = extract_trimmed_str_list(obj, "prodExclude");
            cfg.prod.prod_command = extract_trimmed_command(obj, "prodCommand");
        }
    }
    let speed_prod = load_iteration_speed_prod_config(repo)?;
    if cfg.prod.prod_include.is_empty() {
        cfg.prod.prod_include = speed_prod.prod_include;
    }
    if cfg.prod.prod_exclude.is_empty() {
        cfg.prod.prod_exclude = speed_prod.prod_exclude;
    }
    if cfg.prod.prod_command.is_none() {
        cfg.prod.prod_command = speed_prod.prod_command;
    }
    Ok(cfg)
}

/// Fast O(path.len()) matcher equivalent to `DEFAULT_EXCLUDE_GLOBS`, avoiding 15 recursive
/// `review::glob_match` calls per file on 10k+ file repositories.
fn is_default_excluded_fast(norm: &str) -> bool {
    let (dir_part, base) = match norm.rsplit_once('/') {
        Some((d, b)) => (Some(d), b),
        None => (None, norm),
    };
    if base.ends_with(".lock")
        || base == "pnpm-lock.yaml"
        || base == "package-lock.json"
        || base.ends_with(".min.js")
        || base.ends_with(".snap")
        || base.ends_with(".golden.md")
    {
        return true;
    }
    if let Some(d) = dir_part {
        for seg in d.split('/') {
            if matches!(
                seg,
                "generated" | "gen" | "dist" | "build" | "target" | "__snapshots__"
            ) {
                return true;
            }
        }
    }
    false
}

/// Check if a repo-relative path is excluded by default globs and repo `lineStats.exclude`.
/// Evaluated in order (default excludes first, then repo rules); later rules override earlier ones,
/// and `!` re-includes matching paths (no `add:` prefix).
pub fn is_excluded(path: &str, repo_rules: &[String]) -> bool {
    let norm = path.trim_start_matches("./");
    let mut excluded = is_default_excluded_fast(norm);
    for raw in repo_rules {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (negated, pattern) = match trimmed.strip_prefix('!') {
            Some(rest) => (true, rest.trim()),
            None => (false, trimmed),
        };
        if pattern.is_empty() {
            continue;
        }
        if review::glob_match(pattern, norm) {
            excluded = !negated;
        }
    }
    excluded
}

/// Classify a non-excluded repo-relative path into Test, Docs, or Code.
/// Tests are checked before Docs so `tests/**/*.md` counts as Test.
pub fn classify_path(path: &str) -> LineCategory {
    let norm = path.trim_start_matches("./");
    let (dir_part, base) = match norm.rsplit_once('/') {
        Some((d, b)) => (Some(d), b),
        None => (None, norm),
    };
    if let Some(d) = dir_part {
        if d.split('/').any(|seg| seg == "tests") {
            return LineCategory::Test;
        }
    }
    if base.ends_with("_test.rs")
        || base.ends_with("_tests.rs")
        || base.ends_with(".test.ts")
        || base.ends_with(".test.tsx")
        || base.ends_with(".spec.ts")
        || (base.starts_with("test_") && base.ends_with(".py"))
    {
        return LineCategory::Test;
    }
    if base.ends_with(".md") {
        return LineCategory::Docs;
    }
    LineCategory::Code
}

/// Programming-language source extensions eligible for `prodCode` by default.
/// Excludes non-code data, config, style, markup, fixture, and dotfile assets
/// (such as `.dxf`, `.svg`, `.csv`, `.tsv`, `.json`, `.toml`, `.yaml`, `.yml`,
/// `.html`, `.css`, `.sql`, `.md`, `.txt`, `.gitignore`, etc.).
pub fn is_source_code_extension(base: &str) -> bool {
    let Some((stem, ext)) = base.rsplit_once('.') else {
        return false;
    };
    if stem.is_empty() || ext.is_empty() {
        return false;
    }
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "rs" | "ts"
            | "tsx"
            | "js"
            | "jsx"
            | "mjs"
            | "cjs"
            | "mts"
            | "cts"
            | "py"
            | "pyi"
            | "go"
            | "java"
            | "kt"
            | "kts"
            | "scala"
            | "groovy"
            | "c"
            | "h"
            | "cc"
            | "cpp"
            | "cxx"
            | "hh"
            | "hpp"
            | "hxx"
            | "m"
            | "mm"
            | "cs"
            | "fs"
            | "fsx"
            | "vb"
            | "swift"
            | "rb"
            | "php"
            | "lua"
            | "pl"
            | "pm"
            | "zig"
            | "nim"
            | "d"
            | "v"
            | "ex"
            | "exs"
            | "erl"
            | "hrl"
            | "hs"
            | "ml"
            | "mli"
            | "clj"
            | "cljs"
            | "cljc"
            | "el"
            | "lisp"
            | "scm"
            | "rkt"
            | "dart"
            | "r"
            | "jl"
            | "sh"
            | "bash"
            | "zsh"
            | "fish"
            | "ps1"
            | "awk"
            | "vue"
            | "svelte"
            | "astro"
            | "sol"
            | "move"
            | "cairo"
            | "wgsl"
            | "glsl"
            | "hlsl"
            | "metal"
            | "cu"
            | "cuh"
            | "sv"
            | "vhd"
            | "vhdl"
            | "f90"
            | "f95"
            | "f03"
            | "ada"
            | "adb"
            | "ads"
            | "s"
            | "asm"
    )
}

fn has_prod_vendor_dir(norm: &str) -> bool {
    let Some((dir_part, _)) = norm.rsplit_once('/') else {
        return false;
    };
    dir_part
        .split('/')
        .any(|seg| matches!(seg, "node_modules" | "third_party" | "vendor"))
}

fn is_prod_test_path(norm: &str) -> bool {
    let (dir_part, base) = match norm.rsplit_once('/') {
        Some((d, b)) => (Some(d), b),
        None => (None, norm),
    };
    if let Some(d) = dir_part {
        if d.split('/').any(|seg| {
            matches!(
                seg,
                "tests" | "test" | "e2e" | "test_support" | "test_fixtures" | "testdata" | "__tests__"
            ) || seg.ends_with("_tests")
        }) {
            return true;
        }
    }
    let Some((stem, ext)) = base.rsplit_once('.') else {
        return false;
    };
    match ext.to_ascii_lowercase().as_str() {
        "rs" => {
            stem == "tests"
                || stem.ends_with("_test")
                || stem.ends_with("_tests")
                || stem == "test_support"
                || stem.ends_with("_test_support")
                || stem == "test_fixtures"
                || stem.ends_with("_test_fixtures")
        }
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "mts" | "cts" => {
            stem == "test-setup"
                || stem
                    .rsplit_once('.')
                    .is_some_and(|(_, tag)| matches!(tag, "test" | "spec" | "test-support"))
        }
        "py" => stem.starts_with("test_") || stem.ends_with("_test") || stem == "conftest",
        "go" => stem.ends_with("_test"),
        _ => false,
    }
}

fn is_default_prod_tooling_path(norm: &str) -> bool {
    let (dir_part, _) = match norm.rsplit_once('/') {
        Some((d, b)) => (Some(d), b),
        None => (None, norm),
    };
    if let Some(d) = dir_part {
        if d.split('/').any(|seg| seg == "scripts") {
            return true;
        }
    }
    let mut segs = norm.split('/').filter(|s| !s.is_empty());
    matches!(
        (segs.next(), segs.next()),
        (Some("xtask" | "tools" | "scripts"), _)
            | (Some("crates"), Some("testkit" | "workspace-hack"))
            | (Some("apps"), Some("ui-sandbox"))
    )
}

fn pattern_explicitly_targets_tooling_root(pattern: &str) -> bool {
    let p = pattern.trim_start_matches("./");
    let mut segs = p.split('/').filter(|s| !s.is_empty());
    matches!(
        (segs.next(), segs.next()),
        (Some("xtask" | "tools" | "scripts"), _)
            | (Some("crates"), Some("testkit" | "workspace-hack"))
            | (Some("apps"), Some("ui-sandbox"))
    )
}

/// Determine whether a non-excluded repo-relative path counts toward `prodCode`
/// (the production code metric compared against `.iteration-speed.json` `size.prodBaseline`).
pub fn is_prod_code_path(path: &str, prod_cfg: &ProdLinesConfig) -> bool {
    let norm = path.trim_start_matches("./");
    let base = norm.rsplit('/').next().unwrap_or(norm);

    let mut is_prod = if prod_cfg.prod_include.is_empty() {
        is_source_code_extension(base)
            && !has_prod_vendor_dir(norm)
            && !is_prod_test_path(norm)
            && !is_default_prod_tooling_path(norm)
    } else {
        let mut matched = false;
        let mut targeted_tooling = false;
        for raw in &prod_cfg.prod_include {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let (negated, pattern) = match trimmed.strip_prefix('!') {
                Some(rest) => (true, rest.trim()),
                None => (false, trimmed),
            };
            if pattern.is_empty() {
                continue;
            }
            if review::glob_match(pattern, norm) {
                matched = !negated;
                if !negated && pattern_explicitly_targets_tooling_root(pattern) {
                    targeted_tooling = true;
                }
            }
        }
        matched
            && !has_prod_vendor_dir(norm)
            && !is_prod_test_path(norm)
            && (targeted_tooling || !is_default_prod_tooling_path(norm))
    };

    for raw in &prod_cfg.prod_exclude {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (negated, pattern) = match trimmed.strip_prefix('!') {
            Some(rest) => (true, rest.trim()),
            None => (false, trimmed),
        };
        if pattern.is_empty() {
            continue;
        }
        if review::glob_match(pattern, norm) {
            is_prod = negated;
        }
    }
    is_prod
}

/// Count production code lines in `text` for repo-relative `path`, reusing the default
/// generated/vendor/test/tooling exclusion rules and stripping inline Rust `#[cfg(test)]` blocks.
/// Returns `None` if `path` is excluded or not considered production code under `prod_cfg`.
pub(crate) fn prod_code_lines(
    path: &str,
    text: &str,
    prod_cfg: &ProdLinesConfig,
) -> Option<usize> {
    if is_excluded(path, &[]) || !is_prod_code_path(path, prod_cfg) {
        return None;
    }
    let total = text.lines().count();
    let inline_test = if path.ends_with(".rs") {
        (split_rust_inline_test_lines(text) as usize).min(total)
    } else {
        0
    };
    Some(total.saturating_sub(inline_test))
}

/// Count physical lines belonging to inline brace-delimited `#[cfg(test)]` /
/// `#[cfg(all(test, ...))]` modules inside a Rust source file.
/// Handles line/nested-block comments, normal/raw strings, char literals, and nested braces
/// without external regex dependencies.
pub fn split_rust_inline_test_lines(text: &str) -> u64 {
    let total = text.lines().count();
    if total == 0 || !text.contains("cfg") {
        return 0;
    }

    let bytes = text.as_bytes();
    let mut offset = 0usize;
    let mut line_start = true;
    let mut test_lines = 0usize;

    while offset < bytes.len() {
        match bytes[offset] {
            b'\n' => {
                offset += 1;
                line_start = true;
            }
            b' ' | b'\t' | b'\r' => {
                offset += 1;
            }
            b'/' if bytes[offset..].starts_with(b"//") => {
                offset = rust_skip_line_comment(bytes, offset);
                line_start = false;
            }
            b'/' if bytes[offset..].starts_with(b"/*") => {
                let Some(next) = rust_skip_block_comment(bytes, offset) else {
                    break;
                };
                offset = next;
                line_start = false;
            }
            b'"' => {
                let Some(next) = rust_skip_normal_string(bytes, offset) else {
                    break;
                };
                offset = next;
                line_start = false;
            }
            b'r' if rust_is_raw_string_start(bytes, offset) => {
                let Some(next) = rust_skip_raw_string(bytes, offset) else {
                    break;
                };
                offset = next;
                line_start = false;
            }
            b'\'' => {
                if let Some(next) = rust_skip_char_literal(text, offset) {
                    offset = next;
                } else {
                    offset += 1;
                }
                line_start = false;
            }
            b'#' if line_start => {
                if rust_matches_cfg_test_attr_start(bytes, offset) {
                    if let Some(open_brace) = rust_followed_by_inline_module_brace(text, offset) {
                        let start_line = rust_line_index_at(bytes, offset);
                        if let Some(close_end) = rust_find_closing_brace(text, open_brace) {
                            let end_line = rust_line_index_at(bytes, close_end - 1);
                            test_lines += end_line - start_line + 1;
                            offset = close_end;
                            line_start = false;
                            continue;
                        }
                        // Unclosed brace: attribute the rest of the file to the test module.
                        test_lines += total.saturating_sub(start_line);
                        break;
                    }
                }
                offset += 1;
                line_start = false;
            }
            _ => {
                offset += 1;
                line_start = false;
            }
        }
    }

    test_lines.min(total) as u64
}

fn rust_line_index_at(bytes: &[u8], pos: usize) -> usize {
    bytes[..pos].iter().filter(|&&b| b == b'\n').count()
}

fn rust_skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while bytes.get(i).is_some_and(u8::is_ascii_whitespace) {
        i += 1;
    }
    i
}

/// Match `^#\s*\[\s*cfg\s*\(\s*(?:test\s*\)\s*\]|all\s*\(\s*test\s*[,\)])` at `start`.
fn rust_matches_cfg_test_attr_start(bytes: &[u8], start: usize) -> bool {
    let mut i = start;
    if bytes.get(i) != Some(&b'#') {
        return false;
    }
    i = rust_skip_ws(bytes, i + 1);
    if bytes.get(i) != Some(&b'[') {
        return false;
    }
    i = rust_skip_ws(bytes, i + 1);
    if !bytes[i..].starts_with(b"cfg") {
        return false;
    }
    i = rust_skip_ws(bytes, i + 3);
    if bytes.get(i) != Some(&b'(') {
        return false;
    }
    i = rust_skip_ws(bytes, i + 1);
    if bytes[i..].starts_with(b"test") {
        let j = rust_skip_ws(bytes, i + 4);
        if bytes.get(j) == Some(&b')') {
            let k = rust_skip_ws(bytes, j + 1);
            return bytes.get(k) == Some(&b']');
        }
        return false;
    }
    if bytes[i..].starts_with(b"all") {
        let mut j = rust_skip_ws(bytes, i + 3);
        if bytes.get(j) != Some(&b'(') {
            return false;
        }
        j = rust_skip_ws(bytes, j + 1);
        if !bytes[j..].starts_with(b"test") {
            return false;
        }
        j = rust_skip_ws(bytes, j + 4);
        return matches!(bytes.get(j), Some(b',' | b')'));
    }
    false
}

/// Match `^(?:pub(?:\s*\([^)]*\))?\s+)?mod\s+(?:r#)?<ident>\s*\{` at `start`, returning the
/// byte offset of `{`.
fn rust_find_inline_module_open_brace(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = start;
    if bytes[i..].starts_with(b"pub") {
        let after_pub = i + 3;
        let next_is_ident = bytes
            .get(after_pub)
            .is_some_and(|&b| rust_is_ident_continue_byte(b));
        if !next_is_ident {
            let mut j = rust_skip_ws(bytes, after_pub);
            let mut had_sep = j > after_pub;
            if bytes.get(j) == Some(&b'(') {
                j += 1;
                while j < bytes.len() && bytes[j] != b')' {
                    j += 1;
                }
                if bytes.get(j) != Some(&b')') {
                    return None;
                }
                j += 1;
                let after_paren = rust_skip_ws(bytes, j);
                had_sep = after_paren > j;
                j = after_paren;
            }
            if had_sep {
                i = j;
            }
        }
    }
    if !bytes[i..].starts_with(b"mod") {
        return None;
    }
    let after_mod = i + 3;
    i = rust_skip_ws(bytes, after_mod);
    if i == after_mod {
        return None;
    }
    if bytes[i..].starts_with(b"r#") {
        i += 2;
    }
    let mut chars = text.get(i..)?.chars();
    let first = chars.next()?;
    if first != '_' && !first.is_alphabetic() {
        return None;
    }
    i += first.len_utf8();
    for ch in chars {
        if ch == '_' || ch.is_alphanumeric() {
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    i = rust_skip_ws(bytes, i);
    (bytes.get(i) == Some(&b'{')).then_some(i)
}

fn rust_followed_by_inline_module_brace(text: &str, start: usize) -> Option<usize> {
    let mut offset = rust_attribute_end(text, start)?;
    loop {
        offset = rust_skip_trivia(text, offset)?;
        if text.as_bytes().get(offset) != Some(&b'#') {
            return rust_find_inline_module_open_brace(text, offset);
        }
        offset = rust_attribute_end(text, offset)?;
    }
}

fn rust_attribute_end(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut offset = rust_skip_ws(bytes, start);
    if bytes.get(offset) != Some(&b'#') {
        return None;
    }
    offset = rust_skip_trivia(text, offset + 1)?;
    if bytes.get(offset) != Some(&b'[') {
        return None;
    }
    let mut depth = 1usize;
    offset += 1;
    while offset < bytes.len() {
        offset = rust_skip_trivia(text, offset)?;
        match *bytes.get(offset)? {
            b'"' => offset = rust_skip_normal_string(bytes, offset)?,
            b'r' if rust_is_raw_string_start(bytes, offset) => {
                offset = rust_skip_raw_string(bytes, offset)?;
            }
            b'\'' => {
                offset = rust_skip_char_literal(text, offset).unwrap_or(offset + 1);
            }
            b'[' => {
                depth += 1;
                offset += 1;
            }
            b']' => {
                depth -= 1;
                offset += 1;
                if depth == 0 {
                    return Some(offset);
                }
            }
            _ => offset += 1,
        }
    }
    None
}

fn rust_skip_trivia(text: &str, mut offset: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    loop {
        offset = rust_skip_ws(bytes, offset);
        if bytes[offset..].starts_with(b"//") {
            offset = rust_skip_line_comment(bytes, offset);
        } else if bytes[offset..].starts_with(b"/*") {
            offset = rust_skip_block_comment(bytes, offset)?;
        } else {
            return Some(offset);
        }
    }
}

fn rust_find_closing_brace(text: &str, open_brace: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    if bytes.get(open_brace) != Some(&b'{') {
        return None;
    }
    let mut depth = 1usize;
    let mut offset = open_brace + 1;
    while offset < bytes.len() {
        match bytes[offset] {
            b'/' if bytes[offset..].starts_with(b"//") => {
                offset = rust_skip_line_comment(bytes, offset);
            }
            b'/' if bytes[offset..].starts_with(b"/*") => {
                offset = rust_skip_block_comment(bytes, offset)?;
            }
            b'"' => {
                offset = rust_skip_normal_string(bytes, offset)?;
            }
            b'r' if rust_is_raw_string_start(bytes, offset) => {
                offset = rust_skip_raw_string(bytes, offset)?;
            }
            b'\'' => {
                offset = rust_skip_char_literal(text, offset).unwrap_or(offset + 1);
            }
            b'{' => {
                depth += 1;
                offset += 1;
            }
            b'}' => {
                depth -= 1;
                offset += 1;
                if depth == 0 {
                    return Some(offset);
                }
            }
            _ => offset += 1,
        }
    }
    None
}

fn rust_skip_line_comment(bytes: &[u8], offset: usize) -> usize {
    offset
        + bytes[offset..]
            .iter()
            .position(|&b| b == b'\n')
            .unwrap_or(bytes.len() - offset)
}

fn rust_skip_block_comment(bytes: &[u8], mut offset: usize) -> Option<usize> {
    let mut depth = 1usize;
    offset += 2;
    while depth > 0 {
        let tail = bytes.get(offset..)?;
        if tail.is_empty() {
            return None;
        }
        if tail.starts_with(b"/*") {
            depth += 1;
            offset += 2;
        } else if tail.starts_with(b"*/") {
            depth -= 1;
            offset += 2;
        } else {
            offset += 1;
        }
    }
    Some(offset)
}

fn rust_skip_normal_string(bytes: &[u8], offset: usize) -> Option<usize> {
    let mut index = offset + 1;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index = index.checked_add(2)?,
            b'"' => return Some(index + 1),
            _ => index += 1,
        }
    }
    None
}

fn rust_is_ident_continue_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || !byte.is_ascii()
}

fn rust_is_raw_string_start(bytes: &[u8], offset: usize) -> bool {
    if bytes.get(offset) != Some(&b'r') {
        return false;
    }
    if offset > 0 {
        let prev = bytes[offset - 1];
        if rust_is_ident_continue_byte(prev) {
            let valid_prefix = matches!(prev, b'b' | b'c')
                && (offset < 2 || !rust_is_ident_continue_byte(bytes[offset - 2]));
            if !valid_prefix {
                return false;
            }
        }
    }
    let mut index = offset + 1;
    while bytes.get(index) == Some(&b'#') {
        index += 1;
    }
    bytes.get(index) == Some(&b'"')
}

fn rust_skip_raw_string(bytes: &[u8], offset: usize) -> Option<usize> {
    let mut index = offset + 1;
    while bytes.get(index) == Some(&b'#') {
        index += 1;
    }
    if bytes.get(index) != Some(&b'"') {
        return None;
    }
    let hashes = index - (offset + 1);
    index += 1;
    while index < bytes.len() {
        if bytes[index] == b'"' {
            let close_end = index + 1 + hashes;
            if close_end <= bytes.len()
                && bytes[index + 1..close_end].iter().all(|&b| b == b'#')
            {
                return Some(close_end);
            }
        }
        index += 1;
    }
    None
}

fn rust_skip_char_literal(text: &str, offset: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    if bytes.get(offset) != Some(&b'\'') {
        return None;
    }
    if bytes.get(offset + 1) == Some(&b'\\') {
        let mut index = offset + 3;
        while index < bytes.len() {
            match bytes[index] {
                b'\'' => return Some(index + 1),
                b'\n' => return None,
                _ => index += 1,
            }
        }
        return None;
    }
    let ch = text.get(offset + 1..)?.chars().next()?;
    if ch == '\'' || ch == '\n' || ch == '\r' {
        return None;
    }
    let end_quote = offset + 1 + ch.len_utf8();
    (bytes.get(end_quote) == Some(&b'\'')).then_some(end_quote + 1)
}

/// Extract `Delegate-Run: <run>` trailer values from a commit message.
pub fn extract_delegate_run_trailers(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in body.lines() {
        let trimmed = line.trim();
        if let Some((key, val)) = trimmed.split_once(':') {
            if key.trim().eq_ignore_ascii_case("delegate-run") {
                let run_id = val.trim();
                if !run_id.is_empty()
                    && !run_id.chars().any(char::is_whitespace)
                    && !out.iter().any(|x| x == run_id)
                {
                    out.push(run_id.to_string());
                }
            }
        }
    }
    out
}

fn is_hex_sha(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn resolve_git_dirs(repo: &Path) -> Option<(PathBuf, PathBuf)> {
    let dot_git = repo.join(".git");
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else if dot_git.is_file() {
        let raw = fs::read_to_string(&dot_git).ok()?;
        let rest = raw.trim().strip_prefix("gitdir:")?.trim();
        if rest.is_empty() {
            return None;
        }
        let p = PathBuf::from(rest);
        let abs = if p.is_absolute() { p } else { repo.join(p) };
        if abs.is_dir() {
            abs
        } else {
            return None;
        }
    } else {
        return None;
    };
    let common_dir = {
        let cd_file = git_dir.join("commondir");
        if cd_file.is_file() {
            let raw = fs::read_to_string(&cd_file).ok()?;
            let rel = raw.trim();
            if rel.is_empty() {
                git_dir.clone()
            } else {
                let p = PathBuf::from(rel);
                if p.is_absolute() {
                    p
                } else {
                    git_dir.join(p)
                }
            }
        } else {
            git_dir.clone()
        }
    };
    if common_dir.join("reftable").exists() {
        return None;
    }
    Some((git_dir, common_dir))
}

fn read_packed_ref(common_dir: &Path, ref_name: &str) -> Option<String> {
    let text = fs::read_to_string(common_dir.join("packed-refs")).ok()?;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('^') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let sha = parts.next()?;
        let name = parts.next()?;
        if name == ref_name && is_hex_sha(sha) {
            return Some(sha.to_string());
        }
    }
    None
}

fn read_ref_raw(git_dir: &Path, common_dir: &Path, ref_name: &str) -> Option<String> {
    let file = if ref_name == "HEAD" {
        git_dir.join("HEAD")
    } else {
        common_dir.join(ref_name)
    };
    if let Ok(text) = fs::read_to_string(&file) {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    if ref_name != "HEAD" {
        return read_packed_ref(common_dir, ref_name);
    }
    None
}

fn resolve_ref_fast(git_dir: &Path, common_dir: &Path, start_ref: &str) -> Option<String> {
    let mut cur = start_ref.to_string();
    for _ in 0..8 {
        let raw = read_ref_raw(git_dir, common_dir, &cur)?;
        if let Some(target) = raw.strip_prefix("ref:") {
            cur = target.trim().to_string();
            continue;
        }
        if is_hex_sha(&raw) {
            return Some(raw);
        }
        return None;
    }
    None
}

/// Resolve the default branch HEAD commit SHA (`origin/HEAD` -> `main` -> `master` -> `HEAD`).
/// Returns `Ok(None)` for a valid empty repository (unborn HEAD with 0 commits),
/// and `Err(reason)` if `repo` cannot be read as a git repository.
fn resolve_default_branch_head(repo: &Path) -> Res<Option<String>> {
    if !repo.is_dir() {
        return Err("目录不存在".into());
    }
    // Fast pure-Rust ref resolution (zero git subprocesses when HEAD is unchanged).
    if let Some((git_dir, common_dir)) = resolve_git_dirs(repo) {
        if let Some(raw_origin_head) = read_ref_raw(&git_dir, &common_dir, "refs/remotes/origin/HEAD")
        {
            if let Some(sym) = raw_origin_head.strip_prefix("ref:").map(str::trim) {
                if let Some(branch) = sym.strip_prefix("refs/remotes/origin/") {
                    if let Some(sha) =
                        resolve_ref_fast(&git_dir, &common_dir, &format!("refs/heads/{branch}"))
                            .or_else(|| {
                                resolve_ref_fast(
                                    &git_dir,
                                    &common_dir,
                                    &format!("refs/remotes/origin/{branch}"),
                                )
                            })
                    {
                        return Ok(Some(sha));
                    }
                }
            }
        }
        for branch in ["main", "master"] {
            if let Some(sha) =
                resolve_ref_fast(&git_dir, &common_dir, &format!("refs/heads/{branch}"))
                    .or_else(|| {
                        resolve_ref_fast(
                            &git_dir,
                            &common_dir,
                            &format!("refs/remotes/origin/{branch}"),
                        )
                    })
            {
                return Ok(Some(sha));
            }
        }
        if let Some(sha) = resolve_ref_fast(&git_dir, &common_dir, "HEAD") {
            return Ok(Some(sha));
        }
    }

    // Fallback to git subprocess (handles reftables, unusual worktree layouts, unborn HEAD, and errors).
    let check = git_command()
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "--git-dir"])
        .output()
        .map_err(|e| e.to_string())?;
    if !check.status.success() {
        let msg = String::from_utf8_lossy(&check.stderr).trim().to_string();
        return Err(if msg.is_empty() {
            "不是有效的 git 仓库".into()
        } else {
            msg
        });
    }

    let rev = |name: &str| -> Option<String> {
        git_text(repo, &["rev-parse", "-q", "--verify", &format!("{name}^{{commit}}")])
            .ok()
            .filter(|s| !s.is_empty())
    };
    if let Ok(sym) = git_text(repo, &["symbolic-ref", "-q", "refs/remotes/origin/HEAD"]) {
        if let Some(branch) = sym.strip_prefix("refs/remotes/origin/") {
            if let Some(sha) = rev(&format!("refs/heads/{branch}"))
                .or_else(|| rev(&format!("refs/remotes/origin/{branch}")))
            {
                return Ok(Some(sha));
            }
        }
    }
    for branch in ["main", "master"] {
        if let Some(sha) = rev(&format!("refs/heads/{branch}"))
            .or_else(|| rev(&format!("refs/remotes/origin/{branch}")))
        {
            return Ok(Some(sha));
        }
    }
    if let Some(sha) = rev("HEAD") {
        return Ok(Some(sha));
    }
    // Valid git repository with unborn HEAD (0 commits).
    if git_text(repo, &["symbolic-ref", "-q", "HEAD"]).is_ok() {
        return Ok(None);
    }
    Err("无法解析默认分支 HEAD".into())
}

/// Parse the output of `git log --no-merges -M -l0 --numstat -z --format=%x1e%H%x1f%ct%x1f%B%x1e`.
/// When `touch_since` is `Some(epoch)`, also counts distinct commits touching each non-excluded
/// code path on or after `epoch` for hotspot scoring (`prod_lines * recent_commits`).
fn parse_git_log_numstat_z_with_touches(
    raw: &[u8],
    exclude_rules: &[String],
    touch_since: Option<i64>,
) -> (Vec<CommitStat>, BTreeMap<String, u32>) {
    let mut commits = Vec::new();
    let mut touches: BTreeMap<String, u32> = BTreeMap::new();
    let mut i = 0usize;
    let n = raw.len();

    while i < n {
        // Advance to next commit record marker 0x1e.
        while i < n && raw[i] != 0x1e {
            i += 1;
        }
        if i >= n {
            break;
        }
        i += 1; // skip opening 0x1e
        let hdr_start = i;
        while i < n && raw[i] != 0x1e {
            i += 1;
        }
        if i >= n {
            break;
        }
        let hdr_bytes = &raw[hdr_start..i];
        i += 1; // skip closing 0x1e
        if i < n && raw[i] == 0 {
            i += 1; // skip NUL terminator emitted by `-z` after format
        }

        // Split header: sha \x1f ct \x1f body
        let mut parts = hdr_bytes.splitn(3, |&b| b == 0x1f);
        let _sha = parts.next();
        let ct_bytes = parts.next().unwrap_or_default();
        let body_bytes = parts.next().unwrap_or_default();
        let ct = std::str::from_utf8(ct_bytes)
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok())
            .unwrap_or(0);
        let body = String::from_utf8_lossy(body_bytes);
        let runs = extract_delegate_run_trailers(&body);
        let track_touch = touch_since.is_some_and(|since| ct >= since);

        let mut code = LineCounts::default();
        let mut test = LineCounts::default();
        let mut docs = LineCounts::default();

        // Parse numstat entries until EOF or next 0x1e commit header.
        loop {
            while i < n && raw[i] == b'\n' {
                i += 1;
            }
            if i >= n || raw[i] == 0x1e {
                break;
            }
            let entry_start = i;
            while i < n && raw[i] != 0 {
                i += 1;
            }
            let entry = &raw[entry_start..i];
            if i < n && raw[i] == 0 {
                i += 1;
            }
            let mut fields = entry.splitn(3, |&b| b == b'\t');
            let Some(add_b) = fields.next() else {
                continue;
            };
            let Some(del_b) = fields.next() else {
                continue;
            };
            let Some(path_b) = fields.next() else {
                continue;
            };

            let target_path_bytes = if path_b.is_empty() {
                // Rename entry: `<added>\t<deleted>\t\0<old>\0<new>\0`
                while i < n && raw[i] != 0 {
                    i += 1;
                }
                if i < n && raw[i] == 0 {
                    i += 1;
                }
                let new_start = i;
                while i < n && raw[i] != 0 {
                    i += 1;
                }
                let new_b = &raw[new_start..i];
                if i < n && raw[i] == 0 {
                    i += 1;
                }
                new_b
            } else {
                path_b
            };

            // Binary files report `-` for added/deleted.
            if add_b == b"-" || del_b == b"-" {
                continue;
            }
            let added = std::str::from_utf8(add_b)
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok())
                .unwrap_or(0);
            let deleted = std::str::from_utf8(del_b)
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok())
                .unwrap_or(0);
            let path = String::from_utf8_lossy(target_path_bytes);
            if is_excluded(&path, exclude_rules) {
                continue;
            }
            let counts = LineCounts { added, deleted };
            match classify_path(&path) {
                LineCategory::Code => {
                    code.add(counts);
                    if track_touch && (added > 0 || deleted > 0) {
                        *touches.entry(path.into_owned()).or_insert(0) += 1;
                    }
                }
                LineCategory::Test => test.add(counts),
                LineCategory::Docs => docs.add(counts),
            }
        }

        commits.push(CommitStat {
            ct,
            runs,
            code,
            test,
            docs,
        });
    }

    if touches.len() > MAX_CACHED_RECENT_TOUCHES {
        let mut ranked: Vec<(String, u32)> = touches.into_iter().collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        ranked.truncate(MAX_CACHED_RECENT_TOUCHES);
        touches = ranked.into_iter().collect();
    }

    (commits, touches)
}

#[cfg(test)]
fn parse_git_log_numstat_z(raw: &[u8], exclude_rules: &[String]) -> Vec<CommitStat> {
    parse_git_log_numstat_z_with_touches(raw, exclude_rules, None).0
}

fn fetch_repo_commits_git(
    repo: &Path,
    head_sha: &str,
    since_epoch: i64,
    touch_since: i64,
    exclude_rules: &[String],
) -> Res<(Vec<CommitStat>, BTreeMap<String, u32>)> {
    // 24h slop ensures minor out-of-order committer dates don't cause git's `--since` to stop early.
    let fetch_since = since_epoch.saturating_sub(DAY_SECS).max(0);
    let since_arg = format!("--since=@{fetch_since}");
    let out = git_command()
        .arg("-C")
        .arg(repo)
        .args([
            "log",
            "--no-merges",
            "-M",
            "-l0",
            "--numstat",
            "-z",
            &since_arg,
            "--format=%x1e%H%x1f%ct%x1f%B%x1e",
            head_sha,
        ])
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("git log 失败（退出码 {:?}）", out.status.code())
        } else {
            stderr
        });
    }
    Ok(parse_git_log_numstat_z_with_touches(
        &out.stdout,
        exclude_rules,
        Some(touch_since),
    ))
}

/// Parse `git ls-tree -r -z <head>` output into `(blob_oid, path)` pairs.
/// Keeps only regular file blobs (`100644`/`100755`), automatically skipping submodules (`160000`)
/// and symlinks (`120000`), and applies `is_excluded`.
fn parse_ls_tree_z(raw: &[u8], exclude_rules: &[String]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for rec in raw.split(|&b| b == 0) {
        if rec.is_empty() {
            continue;
        }
        let Some(tab_pos) = rec.iter().position(|&b| b == b'\t') else {
            continue;
        };
        let meta = std::str::from_utf8(&rec[..tab_pos]).unwrap_or("");
        let mut parts = meta.split(' ');
        let Some(mode) = parts.next() else {
            continue;
        };
        let Some(kind) = parts.next() else {
            continue;
        };
        let Some(oid) = parts.next() else {
            continue;
        };
        if kind != "blob" || (mode != "100644" && mode != "100755") {
            continue;
        }
        let path = String::from_utf8_lossy(&rec[tab_pos + 1..]);
        if is_excluded(&path, exclude_rules) {
            continue;
        }
        out.push((oid.to_string(), path.into_owned()));
    }
    out
}

/// Exclude paths marked with git attributes `binary`, `linguist-generated`, `linguist-vendored`,
/// `generated`, or `vendored` in a single `git check-attr --stdin -z` invocation.
fn filter_git_attr_excluded(
    repo: &Path,
    candidates: Vec<(String, String)>,
) -> Res<Vec<(String, String)>> {
    if candidates.is_empty() {
        return Ok(candidates);
    }
    let mut child = git_command()
        .arg("-C")
        .arg(repo)
        .args([
            "check-attr",
            "--stdin",
            "-z",
            "binary",
            "linguist-generated",
            "linguist-vendored",
            "generated",
            "vendored",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("git check-attr 启动失败：{e}"))?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "git check-attr stdin 不可用".to_string())?;
    let paths_for_writer: Vec<String> = candidates.iter().map(|(_, p)| p.clone()).collect();
    let writer = std::thread::spawn(move || {
        for p in &paths_for_writer {
            if stdin.write_all(p.as_bytes()).is_err() || stdin.write_all(&[0]).is_err() {
                break;
            }
        }
        let _ = stdin.flush();
    });

    let mut stdout_bytes = Vec::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = out.read_to_end(&mut stdout_bytes);
    }
    let mut stderr_bytes = Vec::new();
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_end(&mut stderr_bytes);
    }
    let _ = writer.join();
    let status = child
        .wait()
        .map_err(|e| format!("git check-attr 等待失败：{e}"))?;
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("git check-attr 失败（退出码 {:?}）", status.code())
        } else {
            stderr
        });
    }

    let mut excluded_paths: HashSet<String> = HashSet::new();
    let fields: Vec<&[u8]> = stdout_bytes.split(|&b| b == 0).collect();
    let mut idx = 0usize;
    while idx + 2 < fields.len() {
        let path_b = fields[idx];
        let attr_b = fields[idx + 1];
        let info_b = fields[idx + 2];
        idx += 3;
        if path_b.is_empty() {
            continue;
        }
        let info = std::str::from_utf8(info_b).unwrap_or("");
        let attr = std::str::from_utf8(attr_b).unwrap_or("");
        let is_set = info == "set" || info.eq_ignore_ascii_case("true");
        if is_set
            && matches!(
                attr,
                "binary" | "linguist-generated" | "linguist-vendored" | "generated" | "vendored"
            )
        {
            excluded_paths.insert(String::from_utf8_lossy(path_b).into_owned());
        }
    }

    if excluded_paths.is_empty() {
        Ok(candidates)
    } else {
        Ok(candidates
            .into_iter()
            .filter(|(_, p)| !excluded_paths.contains(p))
            .collect())
    }
}

const BLOB_CACHE_HEADER: &str = "# v2";
const CHAIN_CACHE_VERSION: u64 = 1;
const MAX_RUST_INLINE_SCAN_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct BlobCounts {
    lines: u64,
    rust_inline_test: u64,
}

/// Persistent content-addressed git blob line-count cache (`<state>/line-blob-cache.tsv`).
/// Maps blob OID -> `Some(BlobCounts)` for text blobs or `None` for binary blobs (NUL in first 8KB).
/// Because git blob OIDs are content-addressed hashes, entries never expire and require no hard cap.
#[derive(Debug, Default)]
struct BlobLineCache {
    counts: HashMap<String, Option<BlobCounts>>,
    dirty: bool,
    hits: usize,
    misses: usize,
}

impl BlobLineCache {
    fn path(state: &Path) -> PathBuf {
        state.join("line-blob-cache.tsv")
    }

    fn load(state: &Path) -> Self {
        let p = Self::path(state);
        let Ok(raw) = fs::read_to_string(&p) else {
            return Self::default();
        };
        let mut lines = raw.lines();
        if lines.next().map(str::trim) != Some(BLOB_CACHE_HEADER) {
            return Self::default();
        }
        let mut counts = HashMap::new();
        for line in lines {
            let mut parts = line.split(' ');
            let Some(oid) = parts.next() else {
                continue;
            };
            let Some(val) = parts.next() else {
                continue;
            };
            if oid.is_empty() {
                continue;
            }
            if val == "-" {
                counts.insert(oid.to_string(), None);
            } else if let Ok(n) = val.parse::<u64>() {
                let inline_test = parts
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0)
                    .min(n);
                counts.insert(
                    oid.to_string(),
                    Some(BlobCounts {
                        lines: n,
                        rust_inline_test: inline_test,
                    }),
                );
            }
        }
        Self {
            counts,
            dirty: false,
            hits: 0,
            misses: 0,
        }
    }

    fn save(&mut self, state: &Path) {
        if !self.dirty {
            return;
        }
        use std::fmt::Write as _;
        let mut out = String::with_capacity(self.counts.len() * 52 + 8);
        out.push_str(BLOB_CACHE_HEADER);
        out.push('\n');
        for (oid, val) in &self.counts {
            match val {
                Some(bc) if bc.rust_inline_test > 0 => {
                    let _ = writeln!(out, "{oid} {} {}", bc.lines, bc.rust_inline_test);
                }
                Some(bc) => {
                    let _ = writeln!(out, "{oid} {}", bc.lines);
                }
                None => {
                    let _ = writeln!(out, "{oid} -");
                }
            }
        }
        let _ = atomic_write(Self::path(state), out);
        self.dirty = false;
    }
}

fn file_has_non_comment_lines(path: &Path) -> bool {
    let Ok(raw) = fs::read_to_string(path) else {
        return false;
    };
    raw.lines().any(|l| {
        let t = l.trim();
        !t.is_empty() && !t.starts_with('#')
    })
}

fn config_mentions_attributesfile(path: &Path) -> bool {
    let Ok(raw) = fs::read_to_string(path) else {
        return false;
    };
    raw.to_ascii_lowercase().contains("attributesfile")
}

/// Pure-Rust check for whether `git check-attr` could possibly mark any file excluded.
/// Avoids spawning `git check-attr --stdin -z` and piping thousands of paths on repos without
/// `.gitattributes` or global attributes configuration.
fn repo_may_have_gitattributes(repo: &Path, ls_tree_raw: &[u8]) -> bool {
    if repo.join(".gitattributes").is_file() {
        return true;
    }
    for rec in ls_tree_raw.split(|&b| b == 0) {
        if let Some(tab_pos) = rec.iter().position(|&b| b == b'\t') {
            let p = &rec[tab_pos + 1..];
            if p == b".gitattributes" || p.ends_with(b"/.gitattributes") {
                return true;
            }
        }
    }
    let Some((_git_dir, common_dir)) = resolve_git_dirs(repo) else {
        return true;
    };
    if file_has_non_comment_lines(&common_dir.join("info/attributes")) {
        return true;
    }
    if config_mentions_attributesfile(&common_dir.join("config")) {
        return true;
    }
    let no_system = std::env::var("GIT_CONFIG_NOSYSTEM")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
    if !no_system {
        let sys_cfg = std::env::var_os("GIT_CONFIG_SYSTEM")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/etc/gitconfig"));
        if config_mentions_attributesfile(&sys_cfg) {
            return true;
        }
    }
    if let Some(global_cfg) = std::env::var_os("GIT_CONFIG_GLOBAL").filter(|s| !s.is_empty()) {
        if config_mentions_attributesfile(&PathBuf::from(global_cfg)) {
            return true;
        }
    } else {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|s| !s.is_empty()) {
            let xdg_dir = PathBuf::from(xdg).join("git");
            if file_has_non_comment_lines(&xdg_dir.join("attributes"))
                || config_mentions_attributesfile(&xdg_dir.join("config"))
            {
                return true;
            }
        }
        if let Some(home) = std::env::var_os("HOME").filter(|s| !s.is_empty()) {
            let home_dir = PathBuf::from(home);
            if file_has_non_comment_lines(&home_dir.join(".config/git/attributes"))
                || config_mentions_attributesfile(&home_dir.join(".gitconfig"))
                || config_mentions_attributesfile(&home_dir.join(".config/git/config"))
            {
                return true;
            }
        }
    }
    false
}

fn accumulate_file_counts(
    totals: &mut TotalLineCounts,
    scan: &mut RepoProdScan,
    path: &str,
    counts: BlobCounts,
    prod_cfg: &ProdLinesConfig,
) {
    match classify_path(path) {
        LineCategory::Code => {
            let inline_test = if path.ends_with(".rs") {
                counts.rust_inline_test.min(counts.lines)
            } else {
                0
            };
            let code_lines = counts.lines.saturating_sub(inline_test);
            totals.code = totals.code.saturating_add(code_lines);
            totals.test = totals.test.saturating_add(inline_test);
            if is_prod_code_path(path, prod_cfg) {
                totals.prod_code = totals.prod_code.saturating_add(code_lines);
                scan.record(path, code_lines);
            }
        }
        LineCategory::Test => {
            totals.test = totals.test.saturating_add(counts.lines);
            if !prod_cfg.prod_exclude.is_empty() && is_prod_code_path(path, prod_cfg) {
                totals.prod_code = totals.prod_code.saturating_add(counts.lines);
                scan.record(path, counts.lines);
            }
        }
        LineCategory::Docs => {
            totals.docs = totals.docs.saturating_add(counts.lines);
            if (!prod_cfg.prod_include.is_empty() || !prod_cfg.prod_exclude.is_empty())
                && is_prod_code_path(path, prod_cfg)
            {
                totals.prod_code = totals.prod_code.saturating_add(counts.lines);
                scan.record(path, counts.lines);
            }
        }
    }
}

/// Stream-count lines of candidate blobs using `blob_cache` first, invoking `git cat-file --batch`
/// only for unique uncached blob OIDs. Skips blobs containing NUL in the first 8KB.
fn count_blobs_lines_with_cache(
    repo: &Path,
    entries: &[(String, String)],
    prod_cfg: &ProdLinesConfig,
    blob_cache: &mut BlobLineCache,
) -> Res<(TotalLineCounts, RepoProdScan)> {
    if entries.is_empty() {
        return Ok((TotalLineCounts::default(), RepoProdScan::default()));
    }
    let mut totals = TotalLineCounts::default();
    let mut scan = RepoProdScan::default();
    let mut missing_oids: Vec<String> = Vec::new();
    let mut missing_oid_index: HashMap<&str, usize> = HashMap::new();
    let mut missing_needs_rust_scan: Vec<bool> = Vec::new();
    let mut pending_entries: Vec<(&str, &str)> = Vec::new();

    for (oid, path) in entries {
        if let Some(&cached) = blob_cache.counts.get(oid) {
            blob_cache.hits += 1;
            if let Some(bc) = cached {
                accumulate_file_counts(&mut totals, &mut scan, path, bc, prod_cfg);
            }
        } else {
            blob_cache.misses += 1;
            let is_rs = path.ends_with(".rs");
            if let Some(&idx) = missing_oid_index.get(oid.as_str()) {
                if is_rs {
                    missing_needs_rust_scan[idx] = true;
                }
            } else {
                let idx = missing_oids.len();
                missing_oid_index.insert(oid.as_str(), idx);
                missing_oids.push(oid.clone());
                missing_needs_rust_scan.push(is_rs);
            }
            pending_entries.push((oid.as_str(), path.as_str()));
        }
    }

    if missing_oids.is_empty() {
        return Ok((totals, scan));
    }

    let mut child = git_command()
        .arg("-C")
        .arg(repo)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("git cat-file 启动失败：{e}"))?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "git cat-file stdin 不可用".to_string())?;
    let oids_for_writer = missing_oids.clone();
    let writer = std::thread::spawn(move || {
        for oid in &oids_for_writer {
            if stdin.write_all(oid.as_bytes()).is_err() || stdin.write_all(b"\n").is_err() {
                break;
            }
        }
        let _ = stdin.flush();
    });

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "git cat-file stdout 不可用".to_string())?;
    let mut reader = BufReader::with_capacity(64 * 1024, stdout);
    let mut hdr = String::new();
    let mut buf = [0u8; 65536];
    let mut rust_buf: Vec<u8> = Vec::new();

    for (idx, oid) in missing_oids.iter().enumerate() {
        hdr.clear();
        let n = reader
            .read_line(&mut hdr)
            .map_err(|e| format!("读取 git cat-file 头失败：{e}"))?;
        if n == 0 {
            break;
        }
        let trimmed = hdr.trim_end_matches(['\r', '\n']);
        let mut parts = trimmed.split(' ');
        let _id = parts.next();
        let kind = parts.next().unwrap_or("");
        let size_str = parts.next().unwrap_or("");
        if kind != "blob" {
            continue;
        }
        let Ok(size) = size_str.parse::<u64>() else {
            continue;
        };

        let capture_rust = missing_needs_rust_scan[idx] && size <= MAX_RUST_INLINE_SCAN_BYTES;
        if capture_rust {
            rust_buf.clear();
            rust_buf.reserve(size as usize);
        }

        let mut remaining = size;
        let mut seen: u64 = 0;
        let mut is_binary = false;
        let mut newlines: u64 = 0;
        let mut last_byte: u8 = 0;

        while remaining > 0 {
            let want = (remaining as usize).min(buf.len());
            reader
                .read_exact(&mut buf[..want])
                .map_err(|e| format!("读取 git blob 内容失败：{e}"))?;
            if !is_binary && seen < 8192 {
                let check_len = want.min((8192 - seen) as usize);
                if buf[..check_len].contains(&0u8) {
                    is_binary = true;
                    if capture_rust {
                        rust_buf.clear();
                    }
                }
            }
            if !is_binary {
                newlines += buf[..want].iter().filter(|&&b| b == b'\n').count() as u64;
                if capture_rust {
                    rust_buf.extend_from_slice(&buf[..want]);
                }
            }
            last_byte = buf[want - 1];
            seen += want as u64;
            remaining -= want as u64;
        }

        // Consume trailing LF emitted by `git cat-file --batch` after each object.
        let mut lf = [0u8; 1];
        let _ = reader.read_exact(&mut lf);

        let val = if is_binary {
            None
        } else {
            let lines = newlines + u64::from(seen > 0 && last_byte != b'\n');
            let rust_inline_test = if capture_rust && !rust_buf.is_empty() {
                let text = String::from_utf8_lossy(&rust_buf);
                split_rust_inline_test_lines(&text).min(lines)
            } else {
                0
            };
            Some(BlobCounts {
                lines,
                rust_inline_test,
            })
        };
        blob_cache.counts.insert(oid.clone(), val);
        blob_cache.dirty = true;
    }

    let mut stderr_bytes = Vec::new();
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_end(&mut stderr_bytes);
    }
    let _ = writer.join();
    let status = child
        .wait()
        .map_err(|e| format!("git cat-file 等待失败：{e}"))?;
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("git cat-file 失败（退出码 {:?}）", status.code())
        } else {
            stderr
        });
    }

    for (oid, path) in pending_entries {
        if let Some(&Some(bc)) = blob_cache.counts.get(oid) {
            accumulate_file_counts(&mut totals, &mut scan, path, bc, prod_cfg);
        }
    }
    Ok((totals, scan))
}

fn parse_prod_command_output(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(n) = trimmed.parse::<u64>() {
        return Some(n);
    }
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        if let Some(n) = val.as_u64() {
            return Some(n);
        }
        if let Some(obj) = val.as_object() {
            for key in ["prodCode", "prodLines", "prod_lines", "prod"] {
                if let Some(n) = obj.get(key).and_then(Value::as_u64) {
                    return Some(n);
                }
            }
        }
    }
    None
}

fn run_prod_command(repo: &Path, cmd: &str) -> Res<u64> {
    let out = std::process::Command::new("sh")
        .args(["-c", cmd])
        .current_dir(repo)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("prodCommand 启动失败（{cmd}）：{e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("prodCommand 失败（退出码 {:?}）：{cmd}", out.status.code())
        } else {
            format!("prodCommand 失败（{cmd}）：{stderr}")
        });
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    parse_prod_command_output(&stdout).ok_or_else(|| {
        format!(
            "prodCommand 输出无法解析为生产代码行数（期望整数或含 prodCode/prodLines/prod 的 JSON）：{:?}",
            stdout.trim()
        )
    })
}

/// Compute total tracked non-binary, non-excluded lines at `head_sha` using the 3-category
/// classification (`code` / `test` / `docs`) plus production code (`prod_code`) and zero-extra-I/O
/// production file monolith scan aligned with `.iteration-speed.json` size budgets.
fn compute_repo_total_lines_with_scan(
    repo: &Path,
    head_sha: &str,
    exclude_rules: &[String],
    prod_cfg: &ProdLinesConfig,
    blob_cache: &mut BlobLineCache,
) -> Res<(TotalLineCounts, RepoProdScan)> {
    let out = git_command()
        .arg("-C")
        .arg(repo)
        .args(["ls-tree", "-r", "-z", head_sha])
        .output()
        .map_err(|e| format!("git ls-tree 启动失败：{e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("git ls-tree 失败（退出码 {:?}）", out.status.code())
        } else {
            stderr
        });
    }
    let candidates = parse_ls_tree_z(&out.stdout, exclude_rules);
    let filtered = if repo_may_have_gitattributes(repo, &out.stdout) {
        filter_git_attr_excluded(repo, candidates)?
    } else {
        candidates
    };
    let (mut totals, scan) =
        count_blobs_lines_with_cache(repo, &filtered, prod_cfg, blob_cache)?;
    if let Some(ref cmd) = prod_cfg.prod_command {
        totals.prod_code = run_prod_command(repo, cmd)?;
    }
    Ok((totals, scan))
}

fn compute_repo_total_lines(
    repo: &Path,
    head_sha: &str,
    exclude_rules: &[String],
    prod_cfg: &ProdLinesConfig,
    blob_cache: &mut BlobLineCache,
) -> Res<TotalLineCounts> {
    compute_repo_total_lines_with_scan(repo, head_sha, exclude_rules, prod_cfg, blob_cache)
        .map(|(totals, _)| totals)
}

fn subsystem_key(path: &str) -> String {
    let norm = path.trim_start_matches("./");
    let segs: Vec<&str> = norm.split('/').filter(|s| !s.is_empty()).collect();
    if segs.len() >= 3
        && matches!(
            segs[0],
            "crates"
                | "apps"
                | "packages"
                | "services"
                | "skills"
                | "libs"
                | "modules"
                | "plugins"
                | "cmd"
                | "internal"
                | "pkg"
        )
    {
        format!("{}/{}", segs[0], segs[1])
    } else if segs.len() >= 2 {
        segs[0].to_string()
    } else {
        "(root)".to_string()
    }
}

fn parse_diff_numstat_z_subsystems(
    raw: &[u8],
    exclude_rules: &[String],
    prod_cfg: &ProdLinesConfig,
) -> Vec<SubsystemDelta> {
    let mut by_sub: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut i = 0usize;
    let n = raw.len();
    while i < n {
        let entry_start = i;
        while i < n && raw[i] != 0 {
            i += 1;
        }
        let entry = &raw[entry_start..i];
        if i < n && raw[i] == 0 {
            i += 1;
        }
        if entry.is_empty() {
            continue;
        }
        let mut fields = entry.splitn(3, |&b| b == b'\t');
        let Some(add_b) = fields.next() else {
            continue;
        };
        let Some(del_b) = fields.next() else {
            continue;
        };
        let Some(path_b) = fields.next() else {
            continue;
        };
        let target_path_bytes = if path_b.is_empty() {
            // Rename entry: `<added>\t<deleted>\t\0<old>\0<new>\0`
            while i < n && raw[i] != 0 {
                i += 1;
            }
            if i < n && raw[i] == 0 {
                i += 1;
            }
            let new_start = i;
            while i < n && raw[i] != 0 {
                i += 1;
            }
            let new_b = &raw[new_start..i];
            if i < n && raw[i] == 0 {
                i += 1;
            }
            new_b
        } else {
            path_b
        };
        if add_b == b"-" || del_b == b"-" {
            continue;
        }
        let added = std::str::from_utf8(add_b)
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let deleted = std::str::from_utf8(del_b)
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let path = String::from_utf8_lossy(target_path_bytes);
        if is_excluded(&path, exclude_rules) || !is_prod_code_path(&path, prod_cfg) {
            continue;
        }
        let key = subsystem_key(&path);
        let slot = by_sub.entry(key).or_insert((0, 0));
        slot.0 = slot.0.saturating_add(added);
        slot.1 = slot.1.saturating_add(deleted);
    }

    let mut deltas: Vec<SubsystemDelta> = by_sub
        .into_iter()
        .filter_map(|(subsystem, (added, deleted))| {
            let net_lines = (added as i64).saturating_sub(deleted as i64);
            (net_lines > 0).then_some(SubsystemDelta {
                subsystem,
                net_lines,
                added,
                deleted,
            })
        })
        .collect();
    deltas.sort_by(|a, b| {
        b.net_lines
            .cmp(&a.net_lines)
            .then_with(|| a.subsystem.cmp(&b.subsystem))
    });
    deltas.truncate(5);
    deltas
}

/// Summarize Top-5 net production line growth by top-level subsystem since the last commit
/// touching `.iteration-speed.json` (or `.delegate.json` if `.iteration-speed.json` has none).
/// Fails silently with an empty list so main `delegate lines` output is never disrupted.
fn compute_subsystem_growth_since_baseline(
    repo: &Path,
    head_sha: &str,
    exclude_rules: &[String],
    prod_cfg: &ProdLinesConfig,
) -> Vec<SubsystemDelta> {
    if head_sha.is_empty() {
        return Vec::new();
    }
    let baseline_sha = [".iteration-speed.json", ".delegate.json"]
        .into_iter()
        .find_map(|rel| {
            if !repo.join(rel).is_file() {
                return None;
            }
            let out = git_command()
                .arg("-C")
                .arg(repo)
                .args(["log", "-1", "--format=%H", head_sha, "--", rel])
                .output()
                .ok()?;
            if !out.status.success() {
                return None;
            }
            let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
            (!sha.is_empty()).then_some(sha)
        });
    let Some(base_sha) = baseline_sha else {
        return Vec::new();
    };
    if base_sha == head_sha {
        return Vec::new();
    }
    let range = format!("{base_sha}..{head_sha}");
    let Ok(out) = git_command()
        .arg("-C")
        .arg(repo)
        .args(["diff", "-M", "-l0", "--numstat", "-z", &range])
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    parse_diff_numstat_z_subsystems(&out.stdout, exclude_rules, prod_cfg)
}

fn cache_path(state: &Path) -> PathBuf {
    state.join("line-stats-cache.json")
}

fn load_cache(state: &Path) -> HashMap<String, RepoCacheEntry> {
    let path = cache_path(state);
    if !path.is_file() {
        return HashMap::new();
    }
    let doc = json(&path);
    if doc.get("version").and_then(Value::as_u64) != Some(CACHE_VERSION) {
        return HashMap::new();
    }
    let mut out = HashMap::new();
    if let Some(map) = doc.get("entries").and_then(Value::as_object) {
        for (k, v) in map {
            if let Some(entry) = RepoCacheEntry::from_json(v) {
                out.insert(k.clone(), entry);
            }
        }
    }
    out
}

fn save_cache(state: &Path, cache: &HashMap<String, RepoCacheEntry>) {
    let mut entries = Map::new();
    for (k, v) in cache {
        entries.insert(k.clone(), v.to_json());
    }
    let doc = json!({
        "version": CACHE_VERSION,
        "entries": Value::Object(entries),
    });
    let _ = write_json(cache_path(state), &doc);
}

fn stat_sig(path: &Path) -> String {
    match fs::metadata(path) {
        Ok(m) => format!("{}.{}:{}", m.mtime(), m.mtime_nsec(), m.len()),
        Err(_) => "-".to_string(),
    }
}

fn dir_sig(path: &Path) -> String {
    match fs::metadata(path) {
        Ok(m) => format!("{}.{}", m.mtime(), m.mtime_nsec()),
        Err(_) => "-".to_string(),
    }
}

fn chain_cache_path(state: &Path) -> PathBuf {
    state.join("line-chain-cache.json")
}

#[derive(Debug, Clone)]
struct CachedRunMeta {
    sig: String,
    dir_name: String,
    run: String,
    parent: String,
    scout_run: String,
    scout_tokens: TokenCounts,
    disk_tokens: TokenCounts,
    has_summary: bool,
}

impl CachedRunMeta {
    fn to_json(&self) -> Value {
        let mut obj = Map::new();
        if !self.sig.is_empty() {
            obj.insert("sig".into(), json!(self.sig));
        }
        if !self.dir_name.is_empty() && self.dir_name != self.run {
            obj.insert("dirName".into(), json!(self.dir_name));
        }
        obj.insert("run".into(), json!(self.run));
        if !self.parent.is_empty() {
            obj.insert("parent".into(), json!(self.parent));
        }
        if !self.scout_run.is_empty() {
            obj.insert("scoutRun".into(), json!(self.scout_run));
        }
        if !self.scout_tokens.is_zero() {
            obj.insert(
                "scoutTokens".into(),
                json!([
                    self.scout_tokens.input,
                    self.scout_tokens.output,
                    self.scout_tokens.cache_read
                ]),
            );
        }
        if !self.disk_tokens.is_zero() {
            obj.insert(
                "diskTokens".into(),
                json!([
                    self.disk_tokens.input,
                    self.disk_tokens.output,
                    self.disk_tokens.cache_read
                ]),
            );
        }
        if self.has_summary {
            obj.insert("hasSummary".into(), json!(true));
        }
        Value::Object(obj)
    }

    fn from_json(v: &Value) -> Option<Self> {
        let run = v.get("run")?.as_str()?.to_string();
        let dir_name = v
            .get("dirName")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| run.clone());
        let tok_arr = |k: &str| -> TokenCounts {
            v.get(k)
                .and_then(Value::as_array)
                .filter(|a| a.len() == 3)
                .map(|a| TokenCounts {
                    input: a[0].as_i64().unwrap_or(0),
                    output: a[1].as_i64().unwrap_or(0),
                    cache_read: a[2].as_i64().unwrap_or(0),
                })
                .unwrap_or_default()
        };
        Some(Self {
            sig: s(v, "sig").to_string(),
            dir_name,
            run,
            parent: s(v, "parent").to_string(),
            scout_run: s(v, "scoutRun").to_string(),
            scout_tokens: tok_arr("scoutTokens"),
            disk_tokens: tok_arr("diskTokens"),
            has_summary: b(v, "hasSummary"),
        })
    }
}

#[derive(Debug, Clone)]
struct CachedHistoryRow {
    run: String,
    parent: String,
    scout_run: String,
    tokens: TokenCounts,
}

impl CachedHistoryRow {
    fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("run".into(), json!(self.run));
        if !self.parent.is_empty() {
            obj.insert("parent".into(), json!(self.parent));
        }
        if !self.scout_run.is_empty() {
            obj.insert("scoutRun".into(), json!(self.scout_run));
        }
        if !self.tokens.is_zero() {
            obj.insert(
                "tokens".into(),
                json!([self.tokens.input, self.tokens.output, self.tokens.cache_read]),
            );
        }
        Value::Object(obj)
    }

    fn from_json(v: &Value) -> Option<Self> {
        let run = v.get("run")?.as_str()?.to_string();
        let tokens = v
            .get("tokens")
            .and_then(Value::as_array)
            .filter(|a| a.len() == 3)
            .map(|a| TokenCounts {
                input: a[0].as_i64().unwrap_or(0),
                output: a[1].as_i64().unwrap_or(0),
                cache_read: a[2].as_i64().unwrap_or(0),
            })
            .unwrap_or_default();
        Some(Self {
            run,
            parent: s(v, "parent").to_string(),
            scout_run: s(v, "scoutRun").to_string(),
            tokens,
        })
    }
}

fn inspect_run_record(rec_dir: &Path, dir_name: String, sig: String) -> Option<CachedRunMeta> {
    let meta = json(rec_dir.join("meta.json"));
    if !meta.is_object() {
        return None;
    }
    let run_id = {
        let r = s(&meta, "run");
        if !r.is_empty() {
            r.to_string()
        } else {
            dir_name.clone()
        }
    };
    let parent = s(&meta, "parent").to_string();
    let sum_path = rec_dir.join("summary.json");
    let has_summary = sum_path.is_file();
    let sum = if has_summary {
        json(&sum_path)
    } else {
        Value::Null
    };
    let scout_run = {
        let v = s(&sum, "scoutRun");
        if !v.is_empty() {
            v.to_string()
        } else {
            s(&meta, "scoutRun").to_string()
        }
    };
    let scout_tokens = if sum["scoutTokens"].is_object() {
        TokenCounts::from_json(&sum["scoutTokens"])
    } else if meta["scout"]["tokens"].is_object() {
        TokenCounts::from_json(&meta["scout"]["tokens"])
    } else {
        TokenCounts::default()
    };
    let disk_tokens = if has_summary {
        usage::extract_run_dir_total_tokens(rec_dir)
    } else {
        TokenCounts::default()
    };
    Some(CachedRunMeta {
        sig,
        dir_name,
        run: run_id,
        parent,
        scout_run,
        scout_tokens,
        disk_tokens,
        has_summary,
    })
}

struct ChainIndex {
    parent_of: HashMap<String, String>,
    children_of: HashMap<String, Vec<String>>,
    scout_of: HashMap<String, Vec<String>>,
    history_tokens: HashMap<String, TokenCounts>,
}

impl ChainIndex {
    /// Load parent/child & scoutRun links and run token totals using an mtime-validated incremental
    /// cache (`<state>/line-chain-cache.json`) so unchanged archives, history logs, finished runs,
    /// and the usage ledger are not re-read on every `delegate lines` call.
    fn load_with_tokens_cached(
        state: &Path,
        runs_dirs: &[PathBuf],
    ) -> (Self, HashMap<String, TokenCounts>) {
        let cp = chain_cache_path(state);
        let raw_cache = if cp.is_file() { json(&cp) } else { Value::Null };
        let valid = raw_cache.get("version").and_then(Value::as_u64) == Some(CHAIN_CACHE_VERSION);

        let mut archive_dir_sig = if valid {
            s(&raw_cache, "archiveDirSig").to_string()
        } else {
            String::new()
        };
        let mut archive_entries: HashMap<String, CachedRunMeta> = HashMap::new();
        if valid {
            if let Some(m) = raw_cache.get("archiveEntries").and_then(Value::as_object) {
                for (k, v) in m {
                    if let Some(item) = CachedRunMeta::from_json(v) {
                        archive_entries.insert(k.clone(), item);
                    }
                }
            }
        }
        let mut run_entries: HashMap<String, CachedRunMeta> = HashMap::new();
        if valid {
            if let Some(m) = raw_cache.get("runEntries").and_then(Value::as_object) {
                for (k, v) in m {
                    if let Some(item) = CachedRunMeta::from_json(v) {
                        run_entries.insert(k.clone(), item);
                    }
                }
            }
        }
        let mut history_files: HashMap<String, (String, Vec<CachedHistoryRow>)> = HashMap::new();
        if valid {
            if let Some(m) = raw_cache.get("historyFiles").and_then(Value::as_object) {
                for (k, v) in m {
                    let sig = s(v, "sig").to_string();
                    let rows = v
                        .get("rows")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(CachedHistoryRow::from_json)
                                .collect()
                        })
                        .unwrap_or_default();
                    history_files.insert(k.clone(), (sig, rows));
                }
            }
        }
        let mut ledger_sig = if valid {
            s(&raw_cache, "ledgerSig").to_string()
        } else {
            String::new()
        };
        let mut ledger_tokens: HashMap<String, TokenCounts> = HashMap::new();
        let mut ledger_runs: HashSet<String> = HashSet::new();
        if valid {
            if let Some(m) = raw_cache.get("ledgerTokens").and_then(Value::as_object) {
                for (k, v) in m {
                    if let Some(a) = v.as_array().filter(|a| a.len() == 3) {
                        ledger_tokens.insert(
                            k.clone(),
                            TokenCounts {
                                input: a[0].as_i64().unwrap_or(0),
                                output: a[1].as_i64().unwrap_or(0),
                                cache_read: a[2].as_i64().unwrap_or(0),
                            },
                        );
                    }
                }
            }
            if let Some(arr) = raw_cache.get("ledgerRuns").and_then(Value::as_array) {
                for v in arr {
                    if let Some(r) = v.as_str() {
                        ledger_runs.insert(r.to_string());
                    }
                }
            }
        }

        let mut dirty = !valid;

        // 1. Refresh usage ledger only when `agy-usage.jsonl` mtime/size changed.
        let cur_ledger_sig = stat_sig(&state.join("agy-usage.jsonl"));
        if ledger_sig != cur_ledger_sig {
            let (toks, runs) = usage::ledger_tokens_by_run();
            ledger_tokens = toks;
            ledger_runs = runs;
            ledger_sig = cur_ledger_sig;
            dirty = true;
        }

        // 2. Refresh unarchived run dirs across discovered repos (stat-validated per run dir).
        let mut active_run_keys: Vec<String> = Vec::new();
        let mut seen_run_keys: HashSet<String> = HashSet::new();
        for rdir in runs_dirs {
            let Ok(rd) = fs::read_dir(rdir) else {
                continue;
            };
            for ent in rd.flatten() {
                let run = ent.path();
                let meta_sig = stat_sig(&run.join("meta.json"));
                if meta_sig == "-" {
                    continue;
                }
                let key = run.to_string_lossy().into_owned();
                if !seen_run_keys.insert(key.clone()) {
                    continue;
                }
                let sum_sig = stat_sig(&run.join("summary.json"));
                let sig = format!("{meta_sig}|{sum_sig}");
                let hit = run_entries
                    .get(&key)
                    .is_some_and(|cached| cached.sig == sig);
                if !hit {
                    let dir_name = run
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned();
                    if let Some(item) = inspect_run_record(&run, dir_name, sig) {
                        run_entries.insert(key.clone(), item);
                        dirty = true;
                    }
                }
                active_run_keys.push(key);
            }
        }
        let prev_run_len = run_entries.len();
        run_entries.retain(|k, _| seen_run_keys.contains(k));
        if run_entries.len() != prev_run_len {
            dirty = true;
        }

        // 3. Refresh `<cache>/archive` incrementally only when archive dir mtime changes.
        let arch_root = cache_dir().join("archive");
        let cur_arch_sig = dir_sig(&arch_root);
        if archive_dir_sig != cur_arch_sig {
            let mut present_arch: HashSet<String> = HashSet::new();
            if let Ok(rd) = fs::read_dir(&arch_root) {
                for ent in rd.flatten() {
                    let p = ent.path();
                    if !p.is_dir() {
                        continue;
                    }
                    let dir_name = p
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned();
                    present_arch.insert(dir_name.clone());
                    let rec = p.join("record");
                    let meta_sig = stat_sig(&rec.join("meta.json"));
                    if meta_sig == "-" {
                        continue;
                    }
                    let sum_sig = stat_sig(&rec.join("summary.json"));
                    let sig = format!("{meta_sig}|{sum_sig}");
                    let hit = archive_entries
                        .get(&dir_name)
                        .is_some_and(|cached| cached.sig == sig);
                    if !hit {
                        if let Some(item) = inspect_run_record(&rec, dir_name.clone(), sig) {
                            archive_entries.insert(dir_name, item);
                        }
                    }
                }
            }
            archive_entries.retain(|k, _| present_arch.contains(k));
            archive_dir_sig = cur_arch_sig;
            dirty = true;
        }

        // 4. Refresh `<state>/history/*/history.jsonl` only when each file's mtime/size changes.
        let hist_root = state.join("history");
        let mut present_hist: HashSet<String> = HashSet::new();
        if let Ok(rd) = fs::read_dir(&hist_root) {
            for ent in rd.flatten() {
                let hp = ent.path().join("history.jsonl");
                let sig = stat_sig(&hp);
                if sig == "-" {
                    continue;
                }
                let key = hp.to_string_lossy().into_owned();
                present_hist.insert(key.clone());
                let hit = history_files.get(&key).is_some_and(|(s0, _)| s0 == &sig);
                if !hit {
                    let mut rows = Vec::new();
                    for line in read(&hp).lines() {
                        let Ok(v) = serde_json::from_str::<Value>(line) else {
                            continue;
                        };
                        let run_id = s(&v, "run").to_string();
                        if run_id.is_empty() {
                            continue;
                        }
                        let parent = s(&v, "parent").to_string();
                        let scout_run = s(&v, "scoutRun").to_string();
                        let tok_v = if v["tokensDelta"].is_object() {
                            &v["tokensDelta"]
                        } else {
                            &v["tokens"]
                        };
                        let tokens = TokenCounts::from_json(tok_v);
                        rows.push(CachedHistoryRow {
                            run: run_id,
                            parent,
                            scout_run,
                            tokens,
                        });
                    }
                    history_files.insert(key, (sig, rows));
                    dirty = true;
                }
            }
        }
        let prev_hist_len = history_files.len();
        history_files.retain(|k, _| present_hist.contains(k));
        if history_files.len() != prev_hist_len {
            dirty = true;
        }

        if dirty {
            let mut arch_obj = Map::new();
            for (k, v) in &archive_entries {
                arch_obj.insert(k.clone(), v.to_json());
            }
            let mut run_obj = Map::new();
            for (k, v) in &run_entries {
                run_obj.insert(k.clone(), v.to_json());
            }
            let mut hist_obj = Map::new();
            for (k, (sig, rows)) in &history_files {
                hist_obj.insert(
                    k.clone(),
                    json!({
                        "sig": sig,
                        "rows": rows.iter().map(CachedHistoryRow::to_json).collect::<Vec<_>>(),
                    }),
                );
            }
            let mut led_obj = Map::new();
            for (k, t) in &ledger_tokens {
                led_obj.insert(k.clone(), json!([t.input, t.output, t.cache_read]));
            }
            let mut led_runs: Vec<&String> = ledger_runs.iter().collect();
            led_runs.sort();
            let doc = json!({
                "version": CHAIN_CACHE_VERSION,
                "archiveDirSig": archive_dir_sig,
                "archiveEntries": Value::Object(arch_obj),
                "runEntries": Value::Object(run_obj),
                "historyFiles": Value::Object(hist_obj),
                "ledgerSig": ledger_sig,
                "ledgerTokens": Value::Object(led_obj),
                "ledgerRuns": led_runs,
            });
            let _ = write_json(&cp, &doc);
        }

        // Build final ChainIndex and unified tokens_by_run.
        let mut parent_of: HashMap<String, String> = HashMap::new();
        let mut children_of: HashMap<String, Vec<String>> = HashMap::new();
        let mut scout_of: HashMap<String, Vec<String>> = HashMap::new();
        let mut history_tokens: HashMap<String, TokenCounts> = HashMap::new();

        let mut link = |run_id: String, parent_id: String| {
            if run_id.is_empty() || parent_id.is_empty() || run_id == parent_id {
                return;
            }
            if !parent_of.contains_key(&run_id) {
                parent_of.insert(run_id.clone(), parent_id.clone());
                let kids = children_of.entry(parent_id).or_default();
                if !kids.contains(&run_id) {
                    kids.push(run_id);
                }
            }
        };
        let mut link_scout = |run_id: &str, scout_id: &str| {
            if run_id.is_empty() || scout_id.is_empty() || run_id == scout_id {
                return;
            }
            let list = scout_of.entry(run_id.to_string()).or_default();
            if !list.iter().any(|x| x == scout_id) {
                list.push(scout_id.to_string());
            }
        };

        let mut tokens_by_run = ledger_tokens;
        let mut seen_disk_runs = ledger_runs;

        for key in &active_run_keys {
            let Some(item) = run_entries.get(key) else {
                continue;
            };
            link_scout(&item.run, &item.scout_run);
            if !item.scout_tokens.is_zero() && !item.scout_run.is_empty() {
                history_tokens
                    .entry(item.scout_run.clone())
                    .or_insert(item.scout_tokens);
            }
            link(item.run.clone(), item.parent.clone());
            if item.has_summary
                && seen_disk_runs.insert(item.dir_name.clone())
                && !item.disk_tokens.is_zero()
            {
                tokens_by_run
                    .entry(item.run.clone())
                    .or_default()
                    .add(item.disk_tokens);
            }
        }

        for item in archive_entries.values() {
            link_scout(&item.run, &item.scout_run);
            if !item.scout_tokens.is_zero() && !item.scout_run.is_empty() {
                history_tokens
                    .entry(item.scout_run.clone())
                    .or_insert(item.scout_tokens);
            }
            link(item.run.clone(), item.parent.clone());
            if item.has_summary
                && seen_disk_runs.insert(item.dir_name.clone())
                && !item.disk_tokens.is_zero()
            {
                tokens_by_run
                    .entry(item.run.clone())
                    .or_default()
                    .add(item.disk_tokens);
            }
        }

        for (_, rows) in history_files.values() {
            for row in rows {
                link_scout(&row.run, &row.scout_run);
                link(row.run.clone(), row.parent.clone());
                if !row.tokens.is_zero() {
                    history_tokens.insert(row.run.clone(), row.tokens);
                }
            }
        }

        for (rid, tok) in usage::live_running_tokens_by_run(state, runs_dirs) {
            tokens_by_run.entry(rid).or_default().add(tok);
        }

        (
            Self {
                parent_of,
                children_of,
                scout_of,
                history_tokens,
            },
            tokens_by_run,
        )
    }

    /// Expand a set of run IDs to include every round in their reply chains (both ancestors and descendants)
    /// as well as any associated `scoutRun` read-only scout runs.
    fn expand_chains(&self, seeds: &BTreeSet<String>) -> BTreeSet<String> {
        let mut visited: BTreeSet<String> = BTreeSet::new();
        let mut queue: VecDeque<String> = VecDeque::new();
        for id in seeds {
            if visited.insert(id.clone()) {
                queue.push_back(id.clone());
            }
        }
        while let Some(cur) = queue.pop_front() {
            if let Some(parent) = self.parent_of.get(&cur) {
                if visited.insert(parent.clone()) {
                    queue.push_back(parent.clone());
                }
            }
            if let Some(kids) = self.children_of.get(&cur) {
                for kid in kids {
                    if visited.insert(kid.clone()) {
                        queue.push_back(kid.clone());
                    }
                }
            }
            if let Some(scouts) = self.scout_of.get(&cur) {
                for sc in scouts {
                    if visited.insert(sc.clone()) {
                        queue.push_back(sc.clone());
                    }
                }
            }
        }
        visited
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SizeBudget {
    pub prod_baseline: u64,
    pub prod_allowance: u64,
}

impl SizeBudget {
    pub fn limit(self) -> u64 {
        self.prod_baseline.saturating_add(self.prod_allowance)
    }

    pub fn to_json(self) -> Value {
        json!({
            "prodBaseline": self.prod_baseline,
            "prodAllowance": self.prod_allowance,
        })
    }
}

/// Read optional `size.prodBaseline` and `size.prodAllowance` from `<repo>/.iteration-speed.json`.
/// Missing files, malformed JSON, or absent/non-u64 fields silently yield `None`.
pub fn load_repo_size_budget(repo: &Path) -> Option<SizeBudget> {
    let raw = fs::read_to_string(repo.join(".iteration-speed.json")).ok()?;
    parse_size_budget_json(&raw)
}

fn parse_size_budget_json(raw: &str) -> Option<SizeBudget> {
    let val: Value = serde_json::from_str(raw).ok()?;
    let size = val.get("size")?;
    Some(SizeBudget {
        prod_baseline: size.get("prodBaseline")?.as_u64()?,
        prod_allowance: size.get("prodAllowance")?.as_u64()?,
    })
}

fn compute_allowance(baseline: u64, raw: Option<&str>) -> Res<u64> {
    let Some(spec) = raw else {
        return Ok(((baseline as f64) * 0.10).round() as u64);
    };
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err("invalid --allowance: value must not be empty".into());
    }
    if let Some(pct_raw) = trimmed.strip_suffix('%') {
        let pct: f64 = pct_raw
            .trim()
            .parse()
            .map_err(|_| format!("invalid --allowance percentage: {spec:?}"))?;
        if !pct.is_finite() || pct < 0.0 {
            return Err(format!(
                "invalid --allowance percentage: {spec:?} (must be >= 0)"
            ));
        }
        return Ok(((baseline as f64) * pct / 100.0).round() as u64);
    }
    let cleaned = trimmed.replace([',', '_'], "");
    cleaned.parse::<u64>().map_err(|_| {
        format!(
            "invalid --allowance: {spec:?} (expected integer lines or percentage such as 10%)"
        )
    })
}

fn write_repo_size_budget(repo: &Path, budget: SizeBudget) -> Res<PathBuf> {
    let path = repo.join(".iteration-speed.json");
    let mut root = if path.exists() {
        let raw = fs::read_to_string(&path)
            .map_err(|e| format!("读取 {} 失败：{e}", path.display()))?;
        if raw.trim().is_empty() {
            Map::new()
        } else {
            let val: Value = serde_json::from_str(&raw)
                .map_err(|e| format!("解析 {} 失败：{e}", path.display()))?;
            match val {
                Value::Object(map) => map,
                _ => {
                    return Err(format!("{} 顶层必须是 JSON 对象", path.display()));
                }
            }
        }
    } else {
        Map::new()
    };

    let size_entry = root
        .entry("size".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if size_entry.is_null() {
        *size_entry = Value::Object(Map::new());
    }
    let Some(size_obj) = size_entry.as_object_mut() else {
        return Err(format!("{} 的 size 字段必须是对象", path.display()));
    };
    size_obj.insert("prodBaseline".to_string(), json!(budget.prod_baseline));
    size_obj.insert("prodAllowance".to_string(), json!(budget.prod_allowance));

    let formatted = serde_json::to_string_pretty(&Value::Object(root))
        .map_err(|e| format!("序列化 {} 失败：{e}", path.display()))?;
    atomic_write(&path, format!("{formatted}\n"))?;
    Ok(path)
}

struct RepoData {
    label: String,
    path: PathBuf,
    head: String,
    commits: Vec<CommitStat>,
    total_lines: TotalLineCounts,
    daily_totals: Vec<DailyTotalPoint>,
    size_budget: Option<SizeBudget>,
    health: RepoHealthStats,
    subsystem_growth: Vec<SubsystemDelta>,
}

struct RepoTotalResult {
    label: String,
    path: PathBuf,
    head: String,
    counts: TotalLineCounts,
    size_budget: Option<SizeBudget>,
    health: RepoHealthStats,
    subsystem_growth: Vec<SubsystemDelta>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GlobalDailyTotal {
    date: String,
    counts: TotalLineCounts,
}

/// Aggregate per-repo cached daily totals without backfilling history.
/// Only emits dates `>= max(first_cached_date)` across repos that have cached points,
/// so adding a newly registered repository later never causes a synthetic step jump.
fn aggregate_global_daily_totals(per_repo: &[&[DailyTotalPoint]]) -> Vec<GlobalDailyTotal> {
    let Some(min_common_date) = per_repo
        .iter()
        .filter_map(|pts| pts.first().map(|p| p.date.as_str()))
        .max()
    else {
        return Vec::new();
    };
    let mut dates: BTreeSet<String> = BTreeSet::new();
    for pts in per_repo {
        for pt in *pts {
            if pt.date.as_str() >= min_common_date {
                dates.insert(pt.date.clone());
            }
        }
    }
    dates
        .into_iter()
        .map(|date| {
            let mut sum = TotalLineCounts::default();
            for pts in per_repo {
                if let Some(pt) = pts.iter().rev().find(|p| p.date.as_str() <= date.as_str()) {
                    sum.add(pt.counts);
                }
            }
            GlobalDailyTotal { date, counts: sum }
        })
        .collect()
}

struct TotalLinesSummary {
    counts: TotalLineCounts,
    by_repo: Vec<RepoTotalResult>,
    daily_totals: Vec<GlobalDailyTotal>,
}

struct RepoError {
    label: String,
    path: PathBuf,
    error: String,
}

struct WindowSpec {
    key: String,
    label: String,
    since_secs: i64,
    since_epoch: i64,
}

struct RepoWindowResult {
    label: String,
    path: PathBuf,
    head: String,
    breakdown: Breakdown,
}

struct WindowResult {
    spec: WindowSpec,
    breakdown: Breakdown,
    delegated_share_pct: Option<f64>,
    delegated_runs: BTreeSet<String>,
    chain_runs: BTreeSet<String>,
    tokens: TokenCounts,
    lines_per_million_tokens: Option<f64>,
    by_repo: Vec<RepoWindowResult>,
}

struct DailyPoint {
    date: String,
    counts: LineCounts,
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn format_window_label(raw: &str, secs: i64) -> String {
    if secs == DAY_SECS {
        return "24 小时".into();
    }
    if secs == SEVEN_DAYS_SECS {
        return "7 天".into();
    }
    if let Some(n) = raw.strip_suffix('d') {
        if !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) {
            return format!("{n} 天");
        }
    }
    if let Some(n) = raw.strip_suffix('h') {
        if !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) {
            return format!("{n} 小时");
        }
    }
    if let Some(n) = raw.strip_suffix('m') {
        if !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) {
            return format!("{n} 分钟");
        }
    }
    raw.to_string()
}

fn assign_repo_labels(repos: &[(PathBuf, PathBuf)]) -> Vec<String> {
    let basenames: Vec<String> = repos
        .iter()
        .map(|(p, _)| {
            p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| p.display().to_string())
        })
        .collect();
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for b in &basenames {
        *counts.entry(b.as_str()).or_default() += 1;
    }
    repos
        .iter()
        .zip(basenames.iter())
        .map(|((p, _), base)| {
            if counts.get(base.as_str()).copied().unwrap_or(0) > 1 {
                if let Some(parent) = p.parent().and_then(|pp| pp.file_name()) {
                    return format!("{}/{base}", parent.to_string_lossy());
                }
            }
            base.clone()
        })
        .collect()
}

fn format_commas(n: u64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (idx, &b) in bytes.iter().enumerate() {
        if idx > 0 && (bytes.len() - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

fn display_width(s: &str) -> usize {
    s.chars()
        .map(|c| {
            let cp = c as u32;
            if (0x1100..=0x115F).contains(&cp)
                || (0x2E80..=0xA4CF).contains(&cp)
                || (0xAC00..=0xD7A3).contains(&cp)
                || (0xF900..=0xFAFF).contains(&cp)
                || (0xFE10..=0xFE19).contains(&cp)
                || (0xFE30..=0xFE6F).contains(&cp)
                || (0xFF00..=0xFF60).contains(&cp)
                || (0xFFE0..=0xFFE6).contains(&cp)
                || (0x20000..=0x2FFFD).contains(&cp)
                || (0x30000..=0x3FFFD).contains(&cp)
            {
                2
            } else {
                1
            }
        })
        .sum()
}

fn pad_right(s: &str, width: usize) -> String {
    let w = display_width(s);
    if w >= width {
        s.to_string()
    } else {
        format!("{s}{}", " ".repeat(width - w))
    }
}

fn pad_left(s: &str, width: usize) -> String {
    let w = display_width(s);
    if w >= width {
        s.to_string()
    } else {
        format!("{}{s}", " ".repeat(width - w))
    }
}

fn pad_center(s: &str, width: usize) -> String {
    let w = display_width(s);
    if w >= width {
        s.to_string()
    } else {
        let total = width - w;
        let left = total / 2;
        let right = total - left;
        format!("{}{s}{}", " ".repeat(left), " ".repeat(right))
    }
}

fn render_human(
    windows: &[WindowResult],
    totals: &TotalLinesSummary,
    by_repo: bool,
    repo_order: &[String],
    errors: &[RepoError],
) -> String {
    let mut out = String::new();
    out.push_str("代码改动（各仓库默认分支，不含合并提交与生成文件）\n");
    if totals.counts.total() > 0 || !totals.by_repo.is_empty() {
        out.push_str(&format!(
            "当前总量  {} 行（代码 {} · 测试 {} · 文档 {}）\n",
            format_commas(totals.counts.total()),
            format_commas(totals.counts.code),
            format_commas(totals.counts.test),
            format_commas(totals.counts.docs),
        ));
    }

    let mut label_w = display_width("每百万 token");
    if by_repo {
        for r in repo_order {
            label_w = label_w.max(display_width(&format!("[{r}]")));
        }
    }

    // Per-column plus/minus widths so `/` aligns vertically across every numeric row.
    struct ColLayout {
        plus_w: usize,
        minus_w: usize,
        width: usize,
    }

    let mut cols: Vec<ColLayout> = Vec::with_capacity(windows.len());
    for w in windows {
        let mut plus_w = 0usize;
        let mut minus_w = 0usize;
        let mut observe = |c: LineCounts| {
            plus_w = plus_w.max(format!("+{}", format_commas(c.added)).len());
            minus_w = minus_w.max(display_width(&format!("{MINUS_SIGN}{}", format_commas(c.deleted))));
        };
        observe(w.breakdown.code.total());
        observe(w.breakdown.test.total());
        observe(w.breakdown.docs.total());
        observe(w.breakdown.total());
        if by_repo {
            for r in &w.by_repo {
                observe(r.breakdown.total());
            }
        }
        let pair_w = plus_w + 3 + minus_w; // ` / ` is 3 cols
        let header_w = display_width(&w.spec.label);
        let pct_str = format_pct(w.delegated_share_pct);
        let tok_str = format_lines_per_m(w.lines_per_million_tokens);
        let width = pair_w
            .max(header_w)
            .max(display_width(&pct_str))
            .max(display_width(&tok_str));
        cols.push(ColLayout {
            plus_w,
            minus_w,
            width,
        });
    }

    let col_gap = "    ";
    let format_pair_cell = |c: LineCounts, lay: &ColLayout| -> String {
        let left = pad_left(&format!("+{}", format_commas(c.added)), lay.plus_w);
        let right = pad_right(
            &format!("{MINUS_SIGN}{}", format_commas(c.deleted)),
            lay.minus_w,
        );
        let cell = format!("{left} / {right}");
        pad_center(&cell, lay.width)
    };

    // Header row
    {
        let mut line = " ".repeat(label_w);
        for (idx, w) in windows.iter().enumerate() {
            line.push_str(col_gap);
            line.push_str(&pad_center(&w.spec.label, cols[idx].width));
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }

    // Category rows + total
    type RowPicker = (&'static str, fn(&Breakdown) -> LineCounts);
    let fixed_rows: [RowPicker; 4] = [
        ("代码", |b| b.code.total()),
        ("测试", |b| b.test.total()),
        ("文档", |b| b.docs.total()),
        ("合计", |b| b.total()),
    ];
    for (label, pick) in fixed_rows {
        let mut line = pad_right(label, label_w);
        for (idx, w) in windows.iter().enumerate() {
            line.push_str(col_gap);
            line.push_str(&format_pair_cell(pick(&w.breakdown), &cols[idx]));
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }

    // Optional per-repo rows right after 合计
    if by_repo {
        for rlabel in repo_order {
            let mut line = pad_right(&format!("[{rlabel}]"), label_w);
            for (idx, w) in windows.iter().enumerate() {
                let c = w
                    .by_repo
                    .iter()
                    .find(|r| &r.label == rlabel)
                    .map(|r| r.breakdown.total())
                    .unwrap_or_default();
                line.push_str(col_gap);
                line.push_str(&format_pair_cell(c, &cols[idx]));
            }
            out.push_str(line.trim_end());
            out.push('\n');
        }
    }

    // 委派占比
    {
        let mut line = pad_right("委派占比", label_w);
        for (idx, w) in windows.iter().enumerate() {
            line.push_str(col_gap);
            line.push_str(&pad_center(&format_pct(w.delegated_share_pct), cols[idx].width));
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }

    // 每百万 token
    {
        let mut line = pad_right("每百万 token", label_w);
        for (idx, w) in windows.iter().enumerate() {
            line.push_str(col_gap);
            line.push_str(&pad_center(
                &format_lines_per_m(w.lines_per_million_tokens),
                cols[idx].width,
            ));
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }

    if by_repo && !totals.by_repo.is_empty() {
        out.push_str("各仓总量\n");
        let total_w = totals
            .by_repo
            .iter()
            .map(|r| format_commas(r.counts.total()).len())
            .max()
            .unwrap_or(1);
        for r in &totals.by_repo {
            let lbl = pad_right(&format!("[{}]", r.label), label_w);
            let tot = pad_left(&format_commas(r.counts.total()), total_w);
            let budget_note = match r.size_budget {
                Some(b) => {
                    let limit = b.limit();
                    let prod = r.counts.prod_code;
                    if prod > limit {
                        let delta = prod.saturating_sub(b.prod_baseline);
                        format!(
                            "；生产 {}（较基线 {} +{}，达体检线 {}；体检后用 delegate lines baseline 更新）",
                            format_commas(prod),
                            format_commas(b.prod_baseline),
                            format_commas(delta),
                            format_commas(limit)
                        )
                    } else {
                        let rem = limit.saturating_sub(prod);
                        format!(
                            "；生产 {} / 门禁 {} + {} = {}，还剩 {}",
                            format_commas(prod),
                            format_commas(b.prod_baseline),
                            format_commas(b.prod_allowance),
                            format_commas(limit),
                            format_commas(rem)
                        )
                    }
                }
                None => String::new(),
            };
            out.push_str(&format!(
                "{lbl}{col_gap}{tot} 行（代码 {} · 测试 {} · 文档 {}{budget_note}）\n",
                format_commas(r.counts.code),
                format_commas(r.counts.test),
                format_commas(r.counts.docs),
            ));
            let sub_indent = format!("{}{col_gap}", " ".repeat(label_w));
            if r.health.over_2500_count > 0 || r.health.over_1500_count > 0 {
                let mut parts: Vec<String> = Vec::new();
                if r.health.over_2500_count > 0 {
                    parts.push(format!("巨石(>2.5k): {}", r.health.over_2500_count));
                }
                if r.health.over_1500_count > 0 {
                    parts.push(format!("超1.5k: {}", r.health.over_1500_count));
                }
                if let Some(hot) = r.health.top_hotspots.first() {
                    parts.push(format!(
                        "热点: {} ({}, {}x/7d)",
                        hot.path,
                        format_commas(hot.prod_lines),
                        hot.recent_commits
                    ));
                } else if let Some(biggest) = r.health.top_monoliths.first() {
                    parts.push(format!(
                        "最大: {} ({})",
                        biggest.path,
                        format_commas(biggest.prod_lines)
                    ));
                }
                out.push_str(&format!("{sub_indent}{}\n", parts.join(" · ")));
            }
            if !r.subsystem_growth.is_empty() {
                let items: Vec<String> = r
                    .subsystem_growth
                    .iter()
                    .map(|sg| format!("{} +{}", sg.subsystem, format_commas(sg.net_lines as u64)))
                    .collect();
                out.push_str(&format!("{sub_indent}基线净增 Top: {}\n", items.join(" · ")));
            }
        }
    }

    for err in errors {
        out.push_str(&format!("（{} 读取失败：{}）\n", err.label, err.error));
    }

    out
}

fn format_pct(pct: Option<f64>) -> String {
    match pct {
        Some(v) => format!("{}%", v.round() as u64),
        None => "—".into(),
    }
}

fn format_lines_per_m(v: Option<f64>) -> String {
    match v {
        Some(val) => format!("{} 行", format_commas(val.round() as u64)),
        None => "—".into(),
    }
}

fn render_json(
    now_ep: i64,
    windows: &[WindowResult],
    daily_7d: &[DailyPoint],
    totals: &TotalLinesSummary,
    errors: &[RepoError],
) -> Value {
    let windows_json: Vec<Value> = windows
        .iter()
        .map(|w| {
            let repos_json: Vec<Value> = w
                .by_repo
                .iter()
                .map(|r| {
                    json!({
                        "repo": r.label,
                        "path": r.path.display().to_string(),
                        "head": r.head,
                        "total": r.breakdown.total().to_json(),
                        "byCategory": r.breakdown.by_category_json(),
                        "byAttribution": r.breakdown.by_attribution_json(),
                    })
                })
                .collect();
            json!({
                "key": w.spec.key,
                "label": w.spec.label,
                "sinceSeconds": w.spec.since_secs,
                "sinceEpoch": w.spec.since_epoch,
                "total": w.breakdown.total().to_json(),
                "byCategory": w.breakdown.by_category_json(),
                "byAttribution": w.breakdown.by_attribution_json(),
                "delegatedSharePct": w.delegated_share_pct.map(round2),
                "delegatedRuns": w.delegated_runs.iter().cloned().collect::<Vec<_>>(),
                "chainRuns": w.chain_runs.iter().cloned().collect::<Vec<_>>(),
                "tokens": w.tokens.to_json_with_total(),
                "linesPerMillionTokens": w.lines_per_million_tokens.map(round2),
                "byRepo": repos_json,
            })
        })
        .collect();
    let daily_json: Vec<Value> = daily_7d
        .iter()
        .map(|d| {
            json!({
                "date": d.date,
                "added": d.counts.added,
                "deleted": d.counts.deleted,
                "churn": d.counts.churn(),
            })
        })
        .collect();
    let total_by_repo_json: Vec<Value> = totals
        .by_repo
        .iter()
        .map(|r| {
            json!({
                "repo": r.label,
                "path": r.path.display().to_string(),
                "head": r.head,
                "total": r.counts.total(),
                "code": r.counts.code,
                "prodCode": r.counts.prod_code,
                "test": r.counts.test,
                "docs": r.counts.docs,
                "sizeBudget": r.size_budget.map(SizeBudget::to_json),
                "over1500Count": r.health.over_1500_count,
                "over2500Count": r.health.over_2500_count,
                "topMonoliths": r.health.top_monoliths.iter().map(FileLineEntry::to_json).collect::<Vec<_>>(),
                "topHotspots": r.health.top_hotspots.iter().map(HotspotEntry::to_json).collect::<Vec<_>>(),
                "subsystemGrowth": r.subsystem_growth.iter().map(SubsystemDelta::to_json).collect::<Vec<_>>(),
            })
        })
        .collect();
    let daily_totals_json: Vec<Value> = totals
        .daily_totals
        .iter()
        .map(|d| {
            json!({
                "date": d.date,
                "total": d.counts.total(),
                "code": d.counts.code,
                "prodCode": d.counts.prod_code,
                "test": d.counts.test,
                "docs": d.counts.docs,
            })
        })
        .collect();
    let total_lines_json = json!({
        "total": totals.counts.total(),
        "code": totals.counts.code,
        "prodCode": totals.counts.prod_code,
        "test": totals.counts.test,
        "docs": totals.counts.docs,
        "byRepo": total_by_repo_json,
        "dailyTotals": daily_totals_json,
    });
    let errors_json: Vec<Value> = errors
        .iter()
        .map(|e| {
            json!({
                "repo": e.label,
                "path": e.path.display().to_string(),
                "error": e.error,
            })
        })
        .collect();
    json!({
        "generatedAt": format_epoch(now_ep, false, "%Y-%m-%dT%H:%M:%SZ"),
        "generatedEpoch": now_ep,
        "totalLines": total_lines_json,
        "windows": windows_json,
        "daily7d": daily_json,
        "errors": errors_json,
    })
}

fn command_baseline(args: &[String]) -> Res<i32> {
    let (pos, flags, kv) = crate::parse_simple(
        "lines baseline",
        args,
        &["--json"],
        &["--allowance", "--repo"],
    )?;
    if let Some(extra) = pos.first() {
        return Err(unrecognized_arg(
            extra,
            &["--allowance", "--repo", "--json"],
            "lines baseline",
        ));
    }
    let json_mode = crate::has(&flags, "--json");
    let start_dir = match crate::value(&kv, "--repo") {
        Some(p) => PathBuf::from(p),
        None => std::env::current_dir().map_err(|e| format!("无法获取当前目录：{e}"))?,
    };
    if !start_dir.exists() {
        return Err(format!("目录不存在：{}", start_dir.display()));
    }
    let top = git_text(&start_dir, &["rev-parse", "--show-toplevel"])
        .map_err(|_| format!("{} 不是有效的 git 仓库", start_dir.display()))?;
    let repo_root = PathBuf::from(top.trim());

    let repo_cfg = load_repo_line_stats_config(&repo_root)?;
    let head_opt = resolve_default_branch_head(&repo_root)?;
    let state = state_dir();
    let (head_sha, counts) = match head_opt {
        Some(sha) => {
            let mut blob_cache = BlobLineCache::load(&state);
            let c = compute_repo_total_lines(
                &repo_root,
                &sha,
                &repo_cfg.exclude,
                &repo_cfg.prod,
                &mut blob_cache,
            )?;
            blob_cache.save(&state);
            (sha, c)
        }
        None => (String::new(), TotalLineCounts::default()),
    };

    let allowance = compute_allowance(counts.prod_code, crate::value(&kv, "--allowance"))?;
    let budget = SizeBudget {
        prod_baseline: counts.prod_code,
        prod_allowance: allowance,
    };
    let config_path = write_repo_size_budget(&repo_root, budget)?;

    if json_mode {
        println!(
            "{}",
            json!({
                "repo": repo_root.display().to_string(),
                "configPath": config_path.display().to_string(),
                "head": head_sha,
                "prodBaseline": budget.prod_baseline,
                "prodAllowance": budget.prod_allowance,
                "limit": budget.limit(),
                "counts": counts.to_json(),
            })
        );
    } else {
        println!(
            "已写入 {}：size.prodBaseline = {}，size.prodAllowance = {}（门禁线 {}）",
            config_path.display(),
            format_commas(budget.prod_baseline),
            format_commas(budget.prod_allowance),
            format_commas(budget.limit()),
        );
    }
    Ok(0)
}

pub fn command(args: &[String]) -> Res<i32> {
    if args.first().map(String::as_str) == Some("baseline") {
        return command_baseline(&args[1..]);
    }
    let (pos, flags, kv) = crate::parse_simple("lines", args, &["--json"], &["--since", "--by"])?;
    if let Some(extra) = pos.first() {
        return Err(unrecognized_arg(
            extra,
            &["baseline", "--json", "--since", "--by"],
            "lines",
        ));
    }
    let json_mode = crate::has(&flags, "--json");
    let by_repo = match crate::value(&kv, "--by") {
        None => false,
        Some("repo") => true,
        Some(other) => {
            return Err(format!("invalid --by value: {other:?} (expected: repo)"));
        }
    };

    let now_ep = epoch() as i64;
    let specs: Vec<WindowSpec> = if let Some(since_raw) = crate::value(&kv, "--since") {
        let secs = seconds(since_raw)?.round() as i64;
        if secs <= 0 {
            return Err(format!("invalid positive duration: {since_raw}"));
        }
        vec![WindowSpec {
            key: since_raw.to_string(),
            label: format_window_label(since_raw, secs),
            since_secs: secs,
            since_epoch: now_ep.saturating_sub(secs),
        }]
    } else {
        vec![
            WindowSpec {
                key: "24h".into(),
                label: "24 小时".into(),
                since_secs: DAY_SECS,
                since_epoch: now_ep.saturating_sub(DAY_SECS),
            },
            WindowSpec {
                key: "7d".into(),
                label: "7 天".into(),
                since_secs: SEVEN_DAYS_SECS,
                since_epoch: now_ep.saturating_sub(SEVEN_DAYS_SECS),
            },
        ]
    };

    let state = state_dir();
    let discovered = crate::index::discover_snapshot_repos(&state, &[], None);
    let mut runs_dirs: Vec<PathBuf> = Vec::new();
    let mut dedup_repos: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut seen_repos: HashSet<PathBuf> = HashSet::new();
    for (repo, runs_dir) in discovered {
        if !runs_dirs.contains(&runs_dir) {
            runs_dirs.push(runs_dir.clone());
        }
        if seen_repos.insert(repo.clone()) {
            dedup_repos.push((repo, runs_dir));
        }
    }

    let labels = assign_repo_labels(&dedup_repos);

    // Build 7 local calendar days ending today for `daily7d`.
    let mut daily_days: Vec<String> = Vec::with_capacity(7);
    for d in (0..7).rev() {
        let ymd = format_epoch(now_ep - d * DAY_SECS, true, "%Y-%m-%d");
        if daily_days.last().is_none_or(|prev| prev != &ymd) {
            daily_days.push(ymd);
        }
    }
    let day_index: HashMap<String, usize> = daily_days
        .iter()
        .enumerate()
        .map(|(i, ymd)| (ymd.clone(), i))
        .collect();

    // Earliest timestamp we need commits from (covers all requested windows + full 7 local days).
    let earliest_needed = specs
        .iter()
        .map(|sp| sp.since_epoch)
        .min()
        .unwrap_or(now_ep - SEVEN_DAYS_SECS)
        .min(now_ep - SEVEN_DAYS_SECS);

    let today_ymd = format_epoch(now_ep, true, "%Y-%m-%d");
    let mut cache = load_cache(&state);
    let mut blob_cache: Option<BlobLineCache> = None;
    let mut cache_dirty = false;
    let mut repos_data: Vec<RepoData> = Vec::new();
    let mut errors: Vec<RepoError> = Vec::new();

    for ((repo, _), label) in dedup_repos.into_iter().zip(labels) {
        // Repo config validation fails closed and names the invalid field.
        let repo_cfg = load_repo_line_stats_config(&repo)?;

        let head_opt = match resolve_default_branch_head(&repo) {
            Ok(h) => h,
            Err(err) => {
                errors.push(RepoError {
                    label,
                    path: repo,
                    error: err,
                });
                continue;
            }
        };
        let Some(head_sha) = head_opt else {
            // Empty git repo with 0 commits.
            let size_budget = load_repo_size_budget(&repo);
            repos_data.push(RepoData {
                label,
                path: repo,
                head: String::new(),
                commits: Vec::new(),
                total_lines: TotalLineCounts::default(),
                daily_totals: Vec::new(),
                size_budget,
                health: RepoHealthStats::default(),
                subsystem_growth: Vec::new(),
            });
            continue;
        };

        let touch_since_7d = now_ep.saturating_sub(SEVEN_DAYS_SECS);
        let cache_key = repo.display().to_string();
        let existing_entry = cache.get(&cache_key).cloned();
        let head_and_exclude_match = existing_entry
            .as_ref()
            .is_some_and(|ent| ent.head == head_sha && ent.exclude_rules == repo_cfg.exclude);
        let head_and_all_rules_match = head_and_exclude_match
            && existing_entry
                .as_ref()
                .is_some_and(|ent| ent.prod_config == repo_cfg.prod);
        let commits_hit = head_and_exclude_match
            && existing_entry
                .as_ref()
                .is_some_and(|ent| ent.covered_since <= earliest_needed);

        let (commits, total_lines, daily_totals, health) = if commits_hit && head_and_all_rules_match {
            let ent = existing_entry.as_ref().unwrap();
            (
                ent.commits.clone(),
                ent.total_lines,
                ent.daily_totals.clone(),
                ent.health.clone(),
            )
        } else {
            let (commits, recent_touches_7d) = if commits_hit {
                let ent = existing_entry.as_ref().unwrap();
                (ent.commits.clone(), ent.recent_touches_7d.clone())
            } else {
                match fetch_repo_commits_git(
                    &repo,
                    &head_sha,
                    earliest_needed,
                    touch_since_7d,
                    &repo_cfg.exclude,
                ) {
                    Ok(pair) => pair,
                    Err(err) => {
                        errors.push(RepoError {
                            label,
                            path: repo,
                            error: err,
                        });
                        continue;
                    }
                }
            };
            let covered_since = if commits_hit {
                existing_entry.as_ref().unwrap().covered_since
            } else {
                earliest_needed
            };
            let (total_lines, daily_totals, health) = if head_and_all_rules_match {
                let ent = existing_entry.as_ref().unwrap();
                (ent.total_lines, ent.daily_totals.clone(), ent.health.clone())
            } else {
                let bc = blob_cache.get_or_insert_with(|| BlobLineCache::load(&state));
                let (total_lines, scan) = match compute_repo_total_lines_with_scan(
                    &repo,
                    &head_sha,
                    &repo_cfg.exclude,
                    &repo_cfg.prod,
                    bc,
                ) {
                    Ok(t) => t,
                    Err(err) => {
                        errors.push(RepoError {
                            label,
                            path: repo,
                            error: err,
                        });
                        continue;
                    }
                };
                let health = scan.into_health(&recent_touches_7d);
                let mut daily_totals = existing_entry
                    .as_ref()
                    .filter(|ent| {
                        ent.exclude_rules == repo_cfg.exclude && ent.prod_config == repo_cfg.prod
                    })
                    .map(|ent| ent.daily_totals.clone())
                    .unwrap_or_default();
                upsert_daily_total(
                    &mut daily_totals,
                    today_ymd.clone(),
                    head_sha.clone(),
                    total_lines,
                );
                (total_lines, daily_totals, health)
            };
            cache.insert(
                cache_key,
                RepoCacheEntry {
                    head: head_sha.clone(),
                    exclude_rules: repo_cfg.exclude.clone(),
                    prod_config: repo_cfg.prod.clone(),
                    covered_since,
                    commits: commits.clone(),
                    recent_touches_7d,
                    total_lines,
                    daily_totals: daily_totals.clone(),
                    health: health.clone(),
                },
            );
            cache_dirty = true;
            (commits, total_lines, daily_totals, health)
        };

        let size_budget = load_repo_size_budget(&repo);
        let over_milestone = size_budget.is_some_and(|b| total_lines.prod_code > b.limit());
        let subsystem_growth = if by_repo || over_milestone {
            compute_subsystem_growth_since_baseline(
                &repo,
                &head_sha,
                &repo_cfg.exclude,
                &repo_cfg.prod,
            )
        } else {
            Vec::new()
        };
        repos_data.push(RepoData {
            label,
            path: repo,
            head: head_sha,
            commits,
            total_lines,
            daily_totals,
            size_budget,
            health,
            subsystem_growth,
        });
    }

    if cache_dirty {
        save_cache(&state, &cache);
    }
    if let Some(ref mut bc) = blob_cache {
        bc.save(&state);
    }

    // Collect daily 7d totals across all successfully read repos.
    let mut daily_counts = vec![LineCounts::default(); daily_days.len()];
    for rd in &repos_data {
        for c in &rd.commits {
            let ymd = format_epoch(c.ct, true, "%Y-%m-%d");
            if let Some(&idx) = day_index.get(&ymd) {
                daily_counts[idx].add(c.total());
            }
        }
    }
    let daily_7d: Vec<DailyPoint> = daily_days
        .into_iter()
        .zip(daily_counts)
        .map(|(date, counts)| DailyPoint { date, counts })
        .collect();

    // Determine whether any window has delegated runs so we only load token/chain indexes when needed.
    let any_delegated = repos_data.iter().any(|rd| {
        rd.commits
            .iter()
            .any(|c| c.ct >= earliest_needed && c.is_delegated())
    });
    let (chain_index, tokens_by_run) = if any_delegated {
        let (ci, tmap) = ChainIndex::load_with_tokens_cached(&state, &runs_dirs);
        (Some(ci), Some(tmap))
    } else {
        (None, None)
    };

    // Aggregate per window.
    let mut results: Vec<WindowResult> = Vec::with_capacity(specs.len());
    for spec in specs {
        let mut total_bd = Breakdown::default();
        let mut delegated_runs: BTreeSet<String> = BTreeSet::new();
        let mut by_repo_vec: Vec<RepoWindowResult> = Vec::with_capacity(repos_data.len());

        for rd in &repos_data {
            let mut rbd = Breakdown::default();
            for c in &rd.commits {
                if c.ct < spec.since_epoch {
                    continue;
                }
                if c.is_delegated() {
                    rbd.code.delegated.add(c.code);
                    rbd.test.delegated.add(c.test);
                    rbd.docs.delegated.add(c.docs);
                    for run_id in &c.runs {
                        delegated_runs.insert(run_id.clone());
                    }
                } else {
                    rbd.code.other.add(c.code);
                    rbd.test.other.add(c.test);
                    rbd.docs.other.add(c.docs);
                }
            }
            total_bd.add(rbd);
            by_repo_vec.push(RepoWindowResult {
                label: rd.label.clone(),
                path: rd.path.clone(),
                head: rd.head.clone(),
                breakdown: rbd,
            });
        }

        let total_churn = total_bd.total().churn();
        let delegated_churn = total_bd.delegated().churn();
        let delegated_share_pct = if total_churn > 0 {
            Some((delegated_churn as f64) * 100.0 / (total_churn as f64))
        } else {
            None
        };

        let chain_runs = if !delegated_runs.is_empty() {
            chain_index
                .as_ref()
                .map(|ci| ci.expand_chains(&delegated_runs))
                .unwrap_or_else(|| delegated_runs.clone())
        } else {
            BTreeSet::new()
        };

        let mut tokens = TokenCounts::default();
        if let (Some(tmap), Some(ci)) = (tokens_by_run.as_ref(), chain_index.as_ref()) {
            for rid in &chain_runs {
                if let Some(t) = tmap.get(rid) {
                    tokens.add(*t);
                } else if let Some(ht) = ci.history_tokens.get(rid) {
                    tokens.add(*ht);
                }
            }
        }
        let total_tokens = tokens.total();
        let lines_per_million_tokens = if total_tokens > 0 {
            Some((delegated_churn as f64) * 1_000_000.0 / (total_tokens as f64))
        } else {
            None
        };

        results.push(WindowResult {
            spec,
            breakdown: total_bd,
            delegated_share_pct,
            delegated_runs,
            chain_runs,
            tokens,
            lines_per_million_tokens,
            by_repo: by_repo_vec,
        });
    }

    // Sort repos descending by the primary window's churn (7d when 2 columns, or the single --since window).
    let sort_win_idx = results.len().saturating_sub(1);
    let mut repo_sort_keys: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    for rd in &repos_data {
        let primary = results
            .get(sort_win_idx)
            .and_then(|w| w.by_repo.iter().find(|r| r.label == rd.label))
            .map(|r| r.breakdown.total().churn())
            .unwrap_or(0);
        let secondary = results
            .first()
            .and_then(|w| w.by_repo.iter().find(|r| r.label == rd.label))
            .map(|r| r.breakdown.total().churn())
            .unwrap_or(0);
        repo_sort_keys.insert(rd.label.clone(), (primary, secondary));
    }
    let mut repo_order: Vec<String> = repos_data.iter().map(|r| r.label.clone()).collect();
    repo_order.sort_by(|a, b| {
        let ka = repo_sort_keys.get(a).copied().unwrap_or((0, 0));
        let kb = repo_sort_keys.get(b).copied().unwrap_or((0, 0));
        kb.0.cmp(&ka.0).then_with(|| kb.1.cmp(&ka.1)).then_with(|| a.cmp(b))
    });
    for w in &mut results {
        w.by_repo.sort_by(|a, b| {
            let ka = repo_sort_keys.get(&a.label).copied().unwrap_or((0, 0));
            let kb = repo_sort_keys.get(&b.label).copied().unwrap_or((0, 0));
            kb.0.cmp(&ka.0)
                .then_with(|| kb.1.cmp(&ka.1))
                .then_with(|| a.label.cmp(&b.label))
        });
    }

    // Aggregate total lines across repos + cached daily trend points (never backfilling history).
    let mut global_totals = TotalLineCounts::default();
    let mut repo_totals: Vec<RepoTotalResult> = Vec::with_capacity(repos_data.len());
    for rd in &repos_data {
        global_totals.add(rd.total_lines);
        repo_totals.push(RepoTotalResult {
            label: rd.label.clone(),
            path: rd.path.clone(),
            head: rd.head.clone(),
            counts: rd.total_lines,
            size_budget: rd.size_budget,
            health: rd.health.clone(),
            subsystem_growth: rd.subsystem_growth.clone(),
        });
    }
    repo_totals.sort_by(|a, b| {
        b.counts
            .total()
            .cmp(&a.counts.total())
            .then_with(|| a.label.cmp(&b.label))
    });
    let per_repo_daily: Vec<&[DailyTotalPoint]> = repos_data
        .iter()
        .map(|rd| rd.daily_totals.as_slice())
        .collect();
    let global_daily_totals = aggregate_global_daily_totals(&per_repo_daily);
    let total_summary = TotalLinesSummary {
        counts: global_totals,
        by_repo: repo_totals,
        daily_totals: global_daily_totals,
    };

    if json_mode {
        println!(
            "{}",
            render_json(now_ep, &results, &daily_7d, &total_summary, &errors)
        );
    } else {
        print!(
            "{}",
            render_human(&results, &total_summary, by_repo, &repo_order, &errors)
        );
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_excludes_and_negation_reinclude() {
        assert!(is_excluded("Cargo.lock", &[]));
        assert!(is_excluded("crates/foo/Cargo.lock", &[]));
        assert!(is_excluded("pnpm-lock.yaml", &[]));
        assert!(is_excluded("package-lock.json", &[]));
        assert!(is_excluded("yarn.lock", &[]));
        assert!(is_excluded("uv.lock", &[]));
        assert!(is_excluded("generated/schema.rs", &[]));
        assert!(is_excluded("src/generated/a/b.ts", &[]));
        assert!(is_excluded("gen/types.rs", &[]));
        assert!(is_excluded("src/gen/api.ts", &[]));
        assert!(is_excluded("dist/bundle.js", &[]));
        assert!(is_excluded("web/dist/app.js", &[]));
        assert!(is_excluded("build/out.js", &[]));
        assert!(is_excluded("packages/a/build/index.js", &[]));
        assert!(is_excluded("target/debug/app.rs", &[]));
        assert!(is_excluded("crates/a/target/foo.rs", &[]));
        assert!(is_excluded("web/vendor.min.js", &[]));
        assert!(is_excluded("app.min.js", &[]));
        assert!(is_excluded("ui/__snapshots__/card.snap", &[]));
        assert!(is_excluded("tests/out.snap", &[]));
        assert!(is_excluded("docs/api.golden.md", &[]));
        assert!(!is_excluded("src/main.rs", &[]));
        // Directory-segment globs must NOT exclude lookalike directory names.
        assert!(!is_excluded("src/codegen/emit.rs", &[]));
        assert!(!is_excluded("src/rebuild/index.rs", &[]));
        assert!(!is_excluded("src/redist/pack.rs", &[]));
        assert!(!is_excluded("src/retarget/link.rs", &[]));

        // Negation re-includes a default-excluded file; later positive re-excludes it.
        let rules = vec![
            "vendor/**".to_string(),
            "!vendor/keep.rs".to_string(),
            "!**/generated/hand.rs".to_string(),
            "!**/gen/hand.rs".to_string(),
            "!web/keep.min.js".to_string(),
        ];
        assert!(is_excluded("vendor/lib.rs", &rules));
        assert!(!is_excluded("vendor/keep.rs", &rules));
        assert!(!is_excluded("src/generated/hand.rs", &rules));
        assert!(is_excluded("src/generated/auto.rs", &rules));
        assert!(!is_excluded("pkg/gen/hand.rs", &rules));
        assert!(is_excluded("pkg/gen/auto.rs", &rules));
        assert!(!is_excluded("web/keep.min.js", &rules));
        assert!(is_excluded("web/other.min.js", &rules));

        // Later rule overrides earlier negation.
        let rules2 = vec![
            "!Cargo.lock".to_string(),
            "Cargo.lock".to_string(),
        ];
        assert!(is_excluded("Cargo.lock", &rules2));
    }

    #[test]
    fn classify_paths_correctly() {
        assert_eq!(classify_path("tests/unit.rs"), LineCategory::Test);
        assert_eq!(classify_path("tests/README.md"), LineCategory::Test);
        assert_eq!(classify_path("crates/a/tests/foo.rs"), LineCategory::Test);
        assert_eq!(classify_path("crates/a/tests/guide.md"), LineCategory::Test);
        assert_eq!(classify_path("src/foo_test.rs"), LineCategory::Test);
        assert_eq!(classify_path("src/foo_tests.rs"), LineCategory::Test);
        assert_eq!(classify_path("web/app.test.ts"), LineCategory::Test);
        assert_eq!(classify_path("web/btn.test.tsx"), LineCategory::Test);
        assert_eq!(classify_path("web/api.spec.ts"), LineCategory::Test);
        assert_eq!(classify_path("scripts/test_lines.py"), LineCategory::Test);
        assert_eq!(classify_path("test_root.py"), LineCategory::Test);

        assert_eq!(classify_path("README.md"), LineCategory::Docs);
        assert_eq!(classify_path("docs/guide.md"), LineCategory::Docs);

        assert_eq!(classify_path("src/main.rs"), LineCategory::Code);
        assert_eq!(classify_path("scripts/verify.sh"), LineCategory::Code);
    }

    #[test]
    fn validate_line_stats_fails_closed() {
        assert!(validate_line_stats_config(None).is_ok());
        assert!(validate_line_stats_config(Some(&json!(null))).is_ok());
        assert!(validate_line_stats_config(Some(&json!({"exclude": ["vendor/**", "!vendor/a.rs"]}))).is_ok());

        let err = validate_line_stats_config(Some(&json!("bad"))).unwrap_err();
        assert!(err.contains("lineStats"), "{err}");

        let err = validate_line_stats_config(Some(&json!({"unknownKey": []}))).unwrap_err();
        assert!(err.contains("unknownKey"), "{err}");

        let err = validate_line_stats_config(Some(&json!({"exclude": "not-array"}))).unwrap_err();
        assert!(err.contains("lineStats.exclude"), "{err}");

        let err = validate_line_stats_config(Some(&json!({"exclude": [123]}))).unwrap_err();
        assert!(err.contains("lineStats.exclude[0]"), "{err}");

        let err = validate_line_stats_config(Some(&json!({"exclude": ["!"]}))).unwrap_err();
        assert!(err.contains("lineStats.exclude[0]"), "{err}");
    }

    #[test]
    fn extract_trailers_handles_single_and_multiple() {
        let msg = "feat: add lines\n\nBody text.\n\nDelegate-Run: 20261126-100000-a\nDelegate-Run: 20261126-100000-b\n";
        assert_eq!(
            extract_delegate_run_trailers(msg),
            vec!["20261126-100000-a", "20261126-100000-b"]
        );
        assert!(extract_delegate_run_trailers("chore: normal commit\n").is_empty());
    }

    #[test]
    fn parse_numstat_z_handles_renames_binaries_and_excludes() {
        let raw = b"\x1eaaaa\x1f1700000000\x1fcommit msg\n\nDelegate-Run: run-1\n\x1e\x00\n-\t-\timg.png\x001\t2\t\x00old/a.rs\x00new/a.rs\x0010\t0\tCargo.lock\x005\t1\ttests/t.rs\x003\t2\tREADME.md\x00";
        let commits = parse_git_log_numstat_z(raw, &[]);
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].ct, 1700000000);
        assert_eq!(commits[0].runs, vec!["run-1"]);
        assert_eq!(commits[0].code, LineCounts { added: 1, deleted: 2 });
        assert_eq!(commits[0].test, LineCounts { added: 5, deleted: 1 });
        assert_eq!(commits[0].docs, LineCounts { added: 3, deleted: 2 });
    }

    #[test]
    fn format_commas_and_human_output() {
        assert_eq!(format_commas(0), "0");
        assert_eq!(format_commas(999), "999");
        assert_eq!(format_commas(1204), "1,204");
        assert_eq!(format_commas(14808), "14,808");
        assert_eq!(format_commas(1000000), "1,000,000");

        let mut b24 = Breakdown::default();
        b24.code.delegated = LineCounts { added: 1204, deleted: 310 };
        b24.test.delegated = LineCounts { added: 640, deleted: 88 };
        b24.docs.other = LineCounts { added: 96, deleted: 40 };
        let w24 = WindowResult {
            spec: WindowSpec {
                key: "24h".into(),
                label: "24 小时".into(),
                since_secs: DAY_SECS,
                since_epoch: 0,
            },
            breakdown: b24,
            delegated_share_pct: Some(82.0),
            delegated_runs: BTreeSet::new(),
            chain_runs: BTreeSet::new(),
            tokens: TokenCounts::default(),
            lines_per_million_tokens: Some(35.0),
            by_repo: vec![],
        };
        let totals = TotalLinesSummary {
            counts: TotalLineCounts {
                code: 10000,
                prod_code: 9000,
                test: 3000,
                docs: 500,
            },
            by_repo: vec![],
            daily_totals: vec![],
        };
        let rendered = render_human(&[w24], &totals, false, &[], &[]);
        assert!(rendered.starts_with("代码改动（各仓库默认分支，不含合并提交与生成文件）\n"));
        assert!(
            rendered.contains("当前总量  13,500 行（代码 10,000 · 测试 3,000 · 文档 500）"),
            "{rendered}"
        );
        assert!(rendered.contains("+1,204 / \u{2212}310"), "{rendered}");
        assert!(rendered.contains("委派占比"), "{rendered}");
        assert!(rendered.contains("82%"), "{rendered}");
        assert!(rendered.contains("每百万 token"), "{rendered}");
        assert!(rendered.contains("35 行"), "{rendered}");
    }

    #[test]
    fn parse_ls_tree_z_skips_submodules_symlinks_and_excluded_files() {
        let raw = concat!(
            "100644 blob 1111111111111111111111111111111111111111\tsrc/main.rs\0",
            "100755 blob 2222222222222222222222222222222222222222\tscripts/verify.sh\0",
            "160000 commit 3333333333333333333333333333333333333333\tthird_party/pi-kit\0",
            "120000 blob 4444444444444444444444444444444444444444\tlink.rs\0",
            "100644 blob 5555555555555555555555555555555555555555\tCargo.lock\0",
            "100644 blob 6666666666666666666666666666666666666666\ttests/foo.rs\0",
            "100644 blob 7777777777777777777777777777777777777777\tREADME.md\0",
        )
        .as_bytes();
        let parsed = parse_ls_tree_z(raw, &[]);
        let paths: Vec<&str> = parsed.iter().map(|(_, p)| p.as_str()).collect();
        assert_eq!(
            paths,
            vec!["src/main.rs", "scripts/verify.sh", "tests/foo.rs", "README.md"]
        );
    }

    #[test]
    fn upsert_daily_total_deduplicates_by_date_and_sorts() {
        let mut pts = Vec::new();
        let c1 = TotalLineCounts { code: 100, prod_code: 90, test: 20, docs: 5 };
        let c2 = TotalLineCounts { code: 120, prod_code: 110, test: 25, docs: 5 };
        let c3 = TotalLineCounts { code: 90, prod_code: 80, test: 10, docs: 5 };
        upsert_daily_total(&mut pts, "2026-11-27".into(), "h1".into(), c1);
        upsert_daily_total(&mut pts, "2026-11-25".into(), "h0".into(), c3);
        upsert_daily_total(&mut pts, "2026-11-27".into(), "h2".into(), c2);
        assert_eq!(pts.len(), 2);
        assert_eq!(pts[0].date, "2026-11-25");
        assert_eq!(pts[0].counts, c3);
        assert_eq!(pts[1].date, "2026-11-27");
        assert_eq!(pts[1].head, "h2");
        assert_eq!(pts[1].counts, c2);
    }

    #[test]
    fn aggregate_global_daily_totals_aligns_to_common_start_date_across_repos() {
        let repo_a = vec![
            DailyTotalPoint {
                date: "2026-11-25".into(),
                head: "a1".into(),
                counts: TotalLineCounts { code: 40_000, prod_code: 35_000, test: 8_000, docs: 2_000 },
            },
            DailyTotalPoint {
                date: "2026-11-27".into(),
                head: "a2".into(),
                counts: TotalLineCounts { code: 41_000, prod_code: 36_000, test: 8_000, docs: 2_000 },
            },
        ];
        // Repo B was registered later on 2026-11-27: must not emit 2026-11-25 (50k -> 401k jump).
        let repo_b_late = vec![DailyTotalPoint {
            date: "2026-11-27".into(),
            head: "b1".into(),
            counts: TotalLineCounts { code: 300_000, prod_code: 250_000, test: 40_000, docs: 10_000 },
        }];
        let empty_repo: Vec<DailyTotalPoint> = Vec::new();
        let aligned = aggregate_global_daily_totals(&[
            repo_a.as_slice(),
            repo_b_late.as_slice(),
            empty_repo.as_slice(),
        ]);
        assert_eq!(aligned.len(), 1);
        assert_eq!(aligned[0].date, "2026-11-27");
        assert_eq!(aligned[0].counts.total(), 401_000);

        // When repo B also has a point on 2026-11-26, both 11-26 (carry-forward A from 11-25)
        // and 11-27 are emitted accurately.
        let repo_b_two = vec![
            DailyTotalPoint {
                date: "2026-11-26".into(),
                head: "b0".into(),
                counts: TotalLineCounts { code: 299_000, prod_code: 249_000, test: 40_000, docs: 10_000 },
            },
            DailyTotalPoint {
                date: "2026-11-27".into(),
                head: "b1".into(),
                counts: TotalLineCounts { code: 300_000, prod_code: 250_000, test: 40_000, docs: 10_000 },
            },
        ];
        let two_days = aggregate_global_daily_totals(&[repo_a.as_slice(), repo_b_two.as_slice()]);
        assert_eq!(two_days.len(), 2);
        assert_eq!(two_days[0].date, "2026-11-26");
        assert_eq!(two_days[0].counts.total(), 399_000);
        assert_eq!(two_days[1].date, "2026-11-27");
        assert_eq!(two_days[1].counts.total(), 401_000);
    }

    #[test]
    fn size_budget_parsing_allowance_and_write_preserves_other_fields() {
        assert_eq!(
            parse_size_budget_json(r#"{"gates":{"full":"6m"},"size":{"prodBaseline":120000,"prodAllowance":15000}}"#),
            Some(SizeBudget {
                prod_baseline: 120_000,
                prod_allowance: 15_000,
            })
        );
        assert_eq!(parse_size_budget_json(r#"{"gates":{"full":"6m"}}"#), None);
        assert_eq!(parse_size_budget_json(r#"{"size":{"prodBaseline":120000}}"#), None);
        assert_eq!(parse_size_budget_json("not json"), None);

        assert_eq!(compute_allowance(100_000, None).unwrap(), 10_000);
        assert_eq!(compute_allowance(55, None).unwrap(), 6);
        assert_eq!(compute_allowance(100_000, Some("15%")).unwrap(), 15_000);
        assert_eq!(compute_allowance(100_000, Some("12.5%")).unwrap(), 12_500);
        assert_eq!(compute_allowance(100_000, Some("25000")).unwrap(), 25_000);
        assert_eq!(compute_allowance(100_000, Some("25,000")).unwrap(), 25_000);
        assert!(compute_allowance(100_000, Some("-5%")).is_err());
        assert!(compute_allowance(100_000, Some("abc")).is_err());
        assert!(compute_allowance(100_000, Some("")).is_err());

        // Write creates new file when absent, then preserves sibling keys on update.
        let tmp = std::env::temp_dir().join(format!(
            "delegate-lines-budget-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let created = write_repo_size_budget(
            &tmp,
            SizeBudget {
                prod_baseline: 42_000,
                prod_allowance: 4_200,
            },
        )
        .unwrap();
        assert_eq!(
            load_repo_size_budget(&tmp),
            Some(SizeBudget {
                prod_baseline: 42_000,
                prod_allowance: 4_200,
            })
        );

        // Seed sibling keys (`gates` + extra field in `size`) and verify update preserves them.
        fs::write(
            &created,
            "{\n  \"gates\": {\n    \"full\": \"5m\"\n  },\n  \"size\": {\n    \"note\": \"keep\",\n    \"prodBaseline\": 1000,\n    \"prodAllowance\": 100\n  }\n}\n",
        )
        .unwrap();
        write_repo_size_budget(
            &tmp,
            SizeBudget {
                prod_baseline: 50_000,
                prod_allowance: 5_000,
            },
        )
        .unwrap();
        let updated: Value = serde_json::from_str(&fs::read_to_string(&created).unwrap()).unwrap();
        assert_eq!(updated["gates"]["full"], "5m");
        assert_eq!(updated["size"]["note"], "keep");
        assert_eq!(updated["size"]["prodBaseline"], 50_000);
        assert_eq!(updated["size"]["prodAllowance"], 5_000);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn blob_line_cache_hits_on_unchanged_oids_when_head_changes() {
        let tmp = std::env::temp_dir().join(format!(
            "delegate-lines-blob-cache-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let repo = tmp.join("repo");
        let state = tmp.join("state");
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::create_dir_all(repo.join("tests")).unwrap();
        fs::create_dir_all(&state).unwrap();

        let run_git = |args: &[&str]| {
            let out = git_command()
                .arg("-C")
                .arg(&repo)
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?} failed: {:?}", out);
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };

        run_git(&["init", "-q", "-b", "main"]);
        fs::write(repo.join("src/a.rs"), "a1\na2\na3\n").unwrap();
        fs::write(repo.join("src/b.rs"), "b1\nb2\n").unwrap();
        fs::write(repo.join("tests/t.rs"), "t1\nt2\nt3\nt4\n").unwrap();
        fs::write(repo.join("README.md"), "# hi\n").unwrap();
        fs::write(repo.join("raw.bin"), b"bin\x00data\nline2\n").unwrap();
        run_git(&["add", "-A"]);
        run_git(&["commit", "-qm", "init"]);
        let h1 = run_git(&["rev-parse", "HEAD"]);

        let default_prod = ProdLinesConfig::default();
        let mut bc1 = BlobLineCache::load(&state);
        let c1 = compute_repo_total_lines(&repo, &h1, &[], &default_prod, &mut bc1).unwrap();
        assert_eq!(
            c1,
            TotalLineCounts {
                code: 5,
                prod_code: 5,
                test: 4,
                docs: 1,
            }
        );
        assert_eq!(bc1.hits, 0);
        assert_eq!(bc1.misses, 5);
        bc1.save(&state);
        assert!(BlobLineCache::path(&state).is_file());

        // Commit a 1-file change: 4 unchanged blobs (including binary!) must hit cache, only 1 miss.
        fs::write(repo.join("src/a.rs"), "a1\na2\na3\na4\na5\n").unwrap();
        run_git(&["add", "src/a.rs"]);
        run_git(&["commit", "-qm", "edit a"]);
        let h2 = run_git(&["rev-parse", "HEAD"]);

        let mut bc2 = BlobLineCache::load(&state);
        let c2 = compute_repo_total_lines(&repo, &h2, &[], &default_prod, &mut bc2).unwrap();
        assert_eq!(
            c2,
            TotalLineCounts {
                code: 7,
                prod_code: 7,
                test: 4,
                docs: 1,
            }
        );
        assert_eq!(bc2.hits, 4, "unchanged blobs including binary must hit cache");
        assert_eq!(bc2.misses, 1, "only the 1 modified blob should miss cache");

        // When all OIDs are cached, count_blobs_lines_with_cache must not invoke git at all.
        let cached_entries: Vec<(String, String)> = bc2
            .counts
            .keys()
            .take(1)
            .map(|oid| (oid.clone(), "src/a.rs".to_string()))
            .collect();
        let nonexistent = tmp.join("does-not-exist-repo");
        let _ = count_blobs_lines_with_cache(&nonexistent, &cached_entries, &default_prod, &mut bc2)
            .expect("fully cached blobs must not invoke git cat-file");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn fast_default_exclude_and_classify_match_glob_tables() {
        let samples = [
            "src/lib.rs",
            "src/codegen/emit.rs",
            "src/gen/types.rs",
            "gen/types.rs",
            "gen",
            "generated/a.rs",
            "pkg/generated/a.rs",
            "dist/bundle.js",
            "build/out.js",
            "target/debug/bin",
            "ui/__snapshots__/a.snap",
            "foo.snap",
            "docs/api.golden.md",
            "web/app.min.js",
            "Cargo.lock",
            "sub/pnpm-lock.yaml",
            "package-lock.json",
            "yarn.lock",
            "uv.lock",
            "tests/unit.rs",
            "tests/README.md",
            "pkg/tests/sub/a.rs",
            "src/tests",
            "src/foo_test.rs",
            "src/foo_tests.rs",
            "web/a.test.ts",
            "web/a.test.tsx",
            "web/a.spec.ts",
            "scripts/test_ok.py",
            "scripts/my_test_ok.py",
            "README.md",
            "docs/guide.md",
        ];
        for p in samples {
            let glob_excl = DEFAULT_EXCLUDE_GLOBS
                .iter()
                .any(|pat| review::glob_match(pat, p));
            assert_eq!(is_default_excluded_fast(p), glob_excl, "exclude mismatch on {p}");
            let glob_cat = if TEST_GLOBS.iter().any(|pat| review::glob_match(pat, p)) {
                LineCategory::Test
            } else if review::glob_match("**/*.md", p) {
                LineCategory::Docs
            } else {
                LineCategory::Code
            };
            assert_eq!(classify_path(p), glob_cat, "classify mismatch on {p}");
        }
    }

    #[test]
    fn split_rust_inline_test_lines_handles_nested_braces_literals_and_edge_cases() {
        let source = r##"fn prod_before() {
    let fake = "
#[cfg(test)]
mod fake_in_string {
}
";
}

#[cfg(test)]
mod tests {
    use super::*;

    fn helper<'a>(_s: &'a str) {
        let open = '{';
        let close = '}';
        let escaped_quote = '\'';
        let unicode = '\u{7d}';
        let raw = r#"}}} not closing {"#;
        let quoted = "}} \" }";
        // comment with }}}}
        /* nested /* } */ comment } */
        if true {
            {
                let _ = (open, close, escaped_quote, unicode, raw, quoted);
            }
        }
    }
}

fn prod_middle() {}

#[cfg(all(test, feature = "infra"))]
#[allow(dead_code)]
pub(crate) mod more_tests {
    fn t() {}
}

fn prod_after() {}
"##;
        let inline = split_rust_inline_test_lines(source);
        assert_eq!(inline, 25);
        assert_eq!(source.lines().count() as u64 - inline, 13);

        // Edge cases
        assert_eq!(split_rust_inline_test_lines(""), 0);
        assert_eq!(
            split_rust_inline_test_lines("fn a() {}\n#[cfg(test)]\nmod broken {\n    fn x() {}\n"),
            3
        );
        assert_eq!(
            split_rust_inline_test_lines("#[cfg(test)]\nmod external;\nfn prod() {}\n"),
            0
        );
        assert_eq!(
            split_rust_inline_test_lines("#[cfg(not(test))]\nmod keep {\n    fn x() {}\n}\n"),
            0
        );
    }

    #[test]
    fn prod_code_path_excludes_non_code_data_tooling_tests_and_honors_overrides() {
        let default_cfg = ProdLinesConfig::default();

        // Product code (including `services/` production services & substring traps like latest/attest/contest)
        for p in [
            "crates/control-plane/src/latest.rs",
            "crates/runtime/src/attest.rs",
            "crates/kernel/src/contest/mod.rs",
            "apps/web/src/components/LatestNotice.tsx",
            "packages/connectors/qq-bridge/src/index.ts",
            "services/body-motion/server.py",
            "services/api/main.py",
            "src/lib.rs",
        ] {
            assert!(is_prod_code_path(p, &default_cfg), "should be prod: {p}");
        }

        // Non-code data/style/config/fixture files excluded from prodCode
        for p in [
            "xtask/fixtures/floor.dxf",
            "assets/plan.dxf",
            "apps/web/src/styles.css",
            "Cargo.toml",
            "docs/report.html",
            "config/schema.json",
            "migrations/001_init.sql",
            "ci/pipeline.yaml",
            "ci/pipeline.yml",
            "assets/icon.svg",
            "data/sample.csv",
            "data/sample.tsv",
            "README.md",
            ".gitignore",
            ".gitattributes",
            "Dockerfile",
        ] {
            assert!(!is_prod_code_path(p, &default_cfg), "non-code should not be prod: {p}");
        }

        // Tooling & vendor & test paths excluded from prodCode
        for p in [
            "xtask/src/gate_record.rs",
            "tools/body-render/harness.ts",
            "scripts/ci/check.py",
            "apps/web/scripts/perf/profile.mjs",
            "crates/testkit/src/lib.rs",
            "crates/workspace-hack/src/lib.rs",
            "apps/ui-sandbox/src/main.tsx",
            "third_party/foo/src/lib.rs",
            "apps/web/node_modules/pkg/index.ts",
            "crates/runtime/tests/integration.rs",
            "crates/runtime/src/tests.rs",
            "crates/runtime/src/lease_tests.rs",
            "crates/runtime/src/kernel_lease_tests/step.rs",
            "crates/control-plane/src/test_support.rs",
            "crates/control-plane/src/test_support/idle_work.rs",
            "crates/runtime/src/test_fixtures.rs",
            "apps/web/src/app.test.tsx",
            "apps/web/src/test-setup.ts",
            "apps/web/e2e/login.ts",
            "apps/web/src/fixtures.test-support.ts",
        ] {
            assert!(!is_prod_code_path(p, &default_cfg), "tooling/test should not be prod: {p}");
        }

        // prodInclude restricting language (still excludes tooling & tests)
        let rust_ts_only = ProdLinesConfig {
            prod_include: vec!["**/*.rs".into(), "**/*.ts".into(), "**/*.tsx".into()],
            prod_exclude: vec![],
            prod_command: None,
        };
        assert!(is_prod_code_path("crates/a/src/lib.rs", &rust_ts_only));
        assert!(!is_prod_code_path("packages/cap/cli.py", &rust_ts_only));
        assert!(!is_prod_code_path("xtask/src/main.rs", &rust_ts_only));
        assert!(!is_prod_code_path("crates/a/tests/t.rs", &rust_ts_only));

        // prodInclude targeting tooling root explicitly includes it (still excluding tests inside)
        let include_tools = ProdLinesConfig {
            prod_include: vec!["tools/**/*.py".into()],
            prod_exclude: vec![],
            prod_command: None,
        };
        assert!(is_prod_code_path("tools/ocr/app.py", &include_tools));
        assert!(!is_prod_code_path("tools/ocr/tests/test_app.py", &include_tools));

        // prodExclude + `!` negation override (including opting out `services/**` when desired)
        let custom_excl = ProdLinesConfig {
            prod_include: vec![],
            prod_exclude: vec![
                "crates/legacy/**".into(),
                "services/**".into(),
                "!tools/api/main.py".into(),
            ],
            prod_command: None,
        };
        assert!(!is_prod_code_path("crates/legacy/src/lib.rs", &custom_excl));
        assert!(!is_prod_code_path("services/body-motion/server.py", &custom_excl));
        assert!(is_prod_code_path("tools/api/main.py", &custom_excl));
    }

    #[test]
    fn validate_and_merge_prod_line_stats_config() {
        assert!(validate_line_stats_config(Some(&json!({
            "exclude": ["vendor/**"],
            "prodInclude": ["**/*.rs", "**/*.ts"],
            "prodExclude": ["crates/bench/**", "!services/core.py"],
            "prodCommand": "echo 12345"
        })))
        .is_ok());

        let err = validate_line_stats_config(Some(&json!({"prodInclude": "bad"}))).unwrap_err();
        assert!(err.contains("lineStats.prodInclude"), "{err}");

        let err = validate_line_stats_config(Some(&json!({"prodExclude": [""]}))).unwrap_err();
        assert!(err.contains("lineStats.prodExclude[0]"), "{err}");

        let err = validate_line_stats_config(Some(&json!({"prodCommand": "   "}))).unwrap_err();
        assert!(err.contains("lineStats.prodCommand"), "{err}");

        let err = validate_line_stats_config(Some(&json!({"prodCommand": 42}))).unwrap_err();
        assert!(err.contains("lineStats.prodCommand"), "{err}");

        assert_eq!(parse_prod_command_output("542710\n"), Some(542_710));
        assert_eq!(parse_prod_command_output(r#"{"prodLines": 577422}"#), Some(577_422));
        assert_eq!(parse_prod_command_output(r#"{"prodCode": 100}"#), Some(100));
        assert_eq!(parse_prod_command_output(r#"{"prod": 99}"#), Some(99));
        assert_eq!(parse_prod_command_output("not a number"), None);

        // Merge `.delegate.json` over `.iteration-speed.json` per field.
        let tmp = std::env::temp_dir().join(format!(
            "delegate-lines-prod-cfg-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        fs::write(
            tmp.join(".iteration-speed.json"),
            r#"{"size":{"prodBaseline":1000,"prodAllowance":100,"prodInclude":["**/*.rs"],"prodExclude":["extra/**"]}}"#,
        )
        .unwrap();
        let cfg1 = load_repo_line_stats_config(&tmp).unwrap();
        assert_eq!(cfg1.prod.prod_include, vec!["**/*.rs"]);
        assert_eq!(cfg1.prod.prod_exclude, vec!["extra/**"]);
        assert_eq!(cfg1.prod.prod_command, None);

        fs::write(
            tmp.join(".delegate.json"),
            r#"{"lineStats":{"prodExclude":["override/**"]}}"#,
        )
        .unwrap();
        let cfg2 = load_repo_line_stats_config(&tmp).unwrap();
        assert_eq!(cfg2.prod.prod_include, vec!["**/*.rs"]);
        assert_eq!(cfg2.prod.prod_exclude, vec!["override/**"]);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn compute_repo_total_lines_splits_inline_cfg_test_and_excludes_data_from_prod() {
        let tmp = std::env::temp_dir().join(format!(
            "delegate-lines-prod-compute-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let repo = tmp.join("repo");
        let state = tmp.join("state");
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::create_dir_all(repo.join("xtask/src")).unwrap();
        fs::create_dir_all(repo.join("assets")).unwrap();
        fs::create_dir_all(&state).unwrap();

        let run_git = |args: &[&str]| {
            let out = git_command()
                .arg("-C")
                .arg(&repo)
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?} failed: {:?}", out);
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };

        run_git(&["init", "-q", "-b", "main"]);
        // 3 prod lines + 4 inline test lines = 7 lines
        fs::write(
            repo.join("src/lib.rs"),
            "pub fn prod() -> u32 {\n    42\n}\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn it_works() {}\n}\n",
        )
        .unwrap();
        // 5 lines tooling (counts in code, NOT prod_code)
        fs::write(
            repo.join("xtask/src/main.rs"),
            "fn main() {}\n// 2\n// 3\n// 4\n// 5\n",
        )
        .unwrap();
        // 6 lines non-code .dxf + 4 lines .css + 2 lines .toml (count in code, NOT prod_code)
        fs::write(repo.join("assets/cad.dxf"), "0\nSECTION\n2\nHEADER\n0\nEOF\n").unwrap();
        fs::write(repo.join("assets/app.css"), "body {\n  color: red;\n  margin: 0;\n}\n").unwrap();
        fs::write(repo.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        run_git(&["add", "-A"]);
        run_git(&["commit", "-qm", "init"]);
        let head = run_git(&["rev-parse", "HEAD"]);

        let mut bc = BlobLineCache::load(&state);
        let counts =
            compute_repo_total_lines(&repo, &head, &[], &ProdLinesConfig::default(), &mut bc)
                .unwrap();
        // src/lib.rs has 3 non-test + 5 inline test lines (`#[cfg(test)]\nmod tests {\n    #[test]\n    fn it_works() {}\n}`)
        assert_eq!(counts.prod_code, 3);
        assert_eq!(counts.test, 5);
        assert_eq!(counts.code, 3 + 5 + 6 + 4 + 2);
        assert_eq!(counts.docs, 0);
        bc.save(&state);

        // Reload v2 blob cache and confirm hits preserve rust_inline_test split!
        let mut bc2 = BlobLineCache::load(&state);
        let counts2 =
            compute_repo_total_lines(&repo, &head, &[], &ProdLinesConfig::default(), &mut bc2)
                .unwrap();
        assert_eq!(counts2, counts);
        assert_eq!(bc2.misses, 0);
        assert_eq!(bc2.hits, 5);

        // Verify prodCommand overrides prod_code cleanly.
        let cmd_cfg = ProdLinesConfig {
            prod_include: vec![],
            prod_exclude: vec![],
            prod_command: Some("printf '{\"prodLines\": 777}'".into()),
        };
        let counts_cmd =
            compute_repo_total_lines(&repo, &head, &[], &cmd_cfg, &mut bc2).unwrap();
        assert_eq!(counts_cmd.prod_code, 777);
        assert_eq!(counts_cmd.code, counts.code);

        // Verify render_human uses prod_code (not raw code) for sizeBudget comparison.
        let summary = TotalLinesSummary {
            counts: TotalLineCounts {
                code: 1_082_740,
                prod_code: 577_422,
                test: 200_000,
                docs: 40_000,
            },
            by_repo: vec![RepoTotalResult {
                label: "norvane".into(),
                path: PathBuf::from("/tmp/norvane"),
                head: "abc".into(),
                counts: TotalLineCounts {
                    code: 1_082_740,
                    prod_code: 577_422,
                    test: 200_000,
                    docs: 40_000,
                },
                size_budget: Some(SizeBudget {
                    prod_baseline: 542_710,
                    prod_allowance: 60_000,
                }),
                health: RepoHealthStats::default(),
                subsystem_growth: vec![],
            }],
            daily_totals: vec![],
        };
        let rendered = render_human(&[], &summary, true, &["norvane".into()], &[]);
        assert!(rendered.contains("生产 577,422"), "{rendered}");
        assert!(rendered.contains("还剩 25,288"), "{rendered}");
        assert!(!rendered.contains("达体检线"), "{rendered}");
        assert!(!rendered.contains("超出门禁"), "{rendered}");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn prod_code_lines_strips_inline_rust_tests_and_skips_non_prod() {
        let cfg = ProdLinesConfig::default();
        let rust_src = "pub fn a() {}\npub fn b() {}\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {}\n}\n";
        assert_eq!(prod_code_lines("crates/core/src/lib.rs", rust_src, &cfg), Some(2));
        assert_eq!(
            prod_code_lines("services/body-motion/server.py", "def run():\n    return 1\n", &cfg),
            Some(2)
        );
        assert_eq!(prod_code_lines("crates/core/tests/it.rs", "fn t() {}\n", &cfg), None);
        assert_eq!(prod_code_lines("crates/core/src/tests.rs", "fn t() {}\n", &cfg), None);
        assert_eq!(prod_code_lines("xtask/src/main.rs", "fn main() {}\n", &cfg), None);
        assert_eq!(prod_code_lines("crates/core/generated/api.rs", "fn gen() {}\n", &cfg), None);
        assert_eq!(prod_code_lines("README.md", "# doc\n", &cfg), None);
    }

    #[test]
    fn monolith_hotspot_scan_cache_v5_and_subsystem_attribution() {
        let tmp = std::env::temp_dir().join(format!(
            "delegate-lines-health-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let repo = tmp.join("repo");
        let state = tmp.join("state");
        fs::create_dir_all(repo.join("crates/core/src")).unwrap();
        fs::create_dir_all(repo.join("services/worker")).unwrap();
        fs::create_dir_all(repo.join("apps/web/src")).unwrap();
        fs::create_dir_all(&state).unwrap();

        let run_git = |args: &[&str]| {
            let out = git_command()
                .arg("-C")
                .arg(&repo)
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?} failed: {:?}", out);
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };

        run_git(&["init", "-q", "-b", "main"]);
        // Baseline commit with `.iteration-speed.json`
        fs::write(
            repo.join(".iteration-speed.json"),
            r#"{"size":{"prodBaseline":1000,"prodAllowance":200}}"#,
        )
        .unwrap();
        // File 1: 2,600 prod lines (> 2,500 monolith & > 1,500)
        fs::write(
            repo.join("crates/core/src/big.rs"),
            "pub fn f() {}\n".repeat(2600),
        )
        .unwrap();
        // File 2: 1,600 prod lines (> 1,500, <= 2,500)
        fs::write(
            repo.join("services/worker/engine.py"),
            "x = 1\n".repeat(1600),
        )
        .unwrap();
        // File 3: 1,000 prod lines + 1,000 inline #[cfg(test)] lines -> prod_lines = 1,000 (NOT > 1,500!)
        let mut with_inline = "pub fn ok() {}\n".repeat(1000);
        with_inline.push_str("#[cfg(test)]\nmod tests {\n");
        with_inline.push_str(&"    fn helper() {}\n".repeat(1000));
        with_inline.push_str("}\n");
        fs::write(repo.join("crates/core/src/tested.rs"), with_inline).unwrap();
        run_git(&["add", "-A"]);
        run_git(&["commit", "-qm", "baseline"]);

        // Two more commits after baseline touching services/worker/engine.py (x2) and apps/web/src/app.ts (x1)
        fs::write(
            repo.join("services/worker/engine.py"),
            "x = 1\n".repeat(1700),
        )
        .unwrap();
        run_git(&["add", "-A"]);
        run_git(&["commit", "-qm", "grow engine 1"]);

        fs::write(
            repo.join("services/worker/engine.py"),
            "x = 1\n".repeat(1750),
        )
        .unwrap();
        fs::write(
            repo.join("apps/web/src/app.ts"),
            "export const v = 1;\n".repeat(40),
        )
        .unwrap();
        run_git(&["add", "-A"]);
        run_git(&["commit", "-qm", "grow engine 2 and web"]);

        let head = run_git(&["rev-parse", "HEAD"]);
        let mut bc = BlobLineCache::load(&state);
        let default_prod = ProdLinesConfig::default();
        let (totals, scan) =
            compute_repo_total_lines_with_scan(&repo, &head, &[], &default_prod, &mut bc).unwrap();
        assert_eq!(totals.prod_code, 2600 + 1750 + 1000 + 40);
        assert_eq!(scan.over_2500_count, 1);
        assert_eq!(scan.over_1500_count, 2);

        let (_, touches) = fetch_repo_commits_git(&repo, &head, 0, 0, &[]).unwrap();
        assert_eq!(touches.get("services/worker/engine.py").copied(), Some(3));
        assert_eq!(touches.get("crates/core/src/big.rs").copied(), Some(1));
        assert_eq!(touches.get("apps/web/src/app.ts").copied(), Some(1));

        let health = scan.into_health(&touches);
        assert_eq!(health.over_2500_count, 1);
        assert_eq!(health.over_1500_count, 2);
        assert_eq!(health.top_monoliths.len(), 2);
        assert_eq!(health.top_monoliths[0].path, "crates/core/src/big.rs");
        assert_eq!(health.top_monoliths[0].prod_lines, 2600);
        assert_eq!(health.top_monoliths[1].path, "services/worker/engine.py");
        assert_eq!(health.top_monoliths[1].prod_lines, 1750);
        // Hotspot score: engine.py = 1750 * 3 = 5250 > big.rs = 2600 * 1 = 2600
        assert_eq!(health.top_hotspots[0].path, "services/worker/engine.py");
        assert_eq!(health.top_hotspots[0].recent_commits, 3);
        assert_eq!(health.top_hotspots[0].score, 1750 * 3);
        assert_eq!(health.top_hotspots[1].path, "crates/core/src/big.rs");

        // Cache v5 round-trip
        let mut cache = HashMap::new();
        cache.insert(
            repo.display().to_string(),
            RepoCacheEntry {
                head: head.clone(),
                exclude_rules: vec![],
                prod_config: default_prod.clone(),
                covered_since: 0,
                commits: vec![],
                recent_touches_7d: touches.clone(),
                total_lines: totals,
                daily_totals: vec![],
                health: health.clone(),
            },
        );
        save_cache(&state, &cache);
        let reloaded = load_cache(&state);
        assert_eq!(reloaded[&repo.display().to_string()].health, health);
        assert_eq!(reloaded[&repo.display().to_string()].recent_touches_7d, touches);

        // Subsystem net growth since `.iteration-speed.json` baseline commit
        let sub_growth = compute_subsystem_growth_since_baseline(&repo, &head, &[], &default_prod);
        assert_eq!(sub_growth.len(), 2, "{sub_growth:?}");
        assert_eq!(sub_growth[0].subsystem, "services/worker");
        assert_eq!(sub_growth[0].net_lines, 150);
        assert_eq!(sub_growth[1].subsystem, "apps/web");
        assert_eq!(sub_growth[1].net_lines, 40);

        // Human render with milestone exceeded + monolith/hotspot summary + subsystem growth
        let summary = TotalLinesSummary {
            counts: totals,
            by_repo: vec![RepoTotalResult {
                label: "demo".into(),
                path: repo.clone(),
                head: head.clone(),
                counts: totals,
                size_budget: Some(SizeBudget {
                    prod_baseline: 1_000,
                    prod_allowance: 200,
                }),
                health,
                subsystem_growth: sub_growth,
            }],
            daily_totals: vec![],
        };
        let rendered = render_human(&[], &summary, true, &["demo".into()], &[]);
        assert!(
            rendered.contains("生产 5,390（较基线 1,000 +4,390，达体检线 1,200；体检后用 delegate lines baseline 更新）"),
            "{rendered}"
        );
        assert!(!rendered.contains("超出门禁"), "{rendered}");
        assert!(!rendered.contains("需整理"), "{rendered}");
        assert!(
            rendered.contains("巨石(>2.5k): 1 · 超1.5k: 2 · 热点: services/worker/engine.py (1,750, 3x/7d)"),
            "{rendered}"
        );
        assert!(
            rendered.contains("基线净增 Top: services/worker +150 · apps/web +40"),
            "{rendered}"
        );

        let _ = fs::remove_dir_all(&tmp);
    }
}
