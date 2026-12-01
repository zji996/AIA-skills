//! Unified, strictly zero-lock, zero-git, zero-subprocess Stop hook kernel
//! serving `delegate hook check --format claude|agy|json` and `delegate hook pending [--json]`.
//!
//! Shares the exact actionable-pending run classification rule with `delegate-tui`:
//! - Actionable pending runs: unapplied non-zero-change write deliveries (leaf of chain),
//!   unanswered questioning runs, unread failed/rejected/error runs (`resultReadAt` empty),
//!   unread read-only `answered` (and unread zero-change) deliveries.
//! - Non-pending runs: read `answered` / read zero-change / read failed/rejected (collected),
//!   `cleaned`, superseded ancestor rounds in a continuation chain, applied, stopped, active.

use crate::common::*;
use crate::work::{self, WorkItem};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub const DEFAULT_STALE_VERIFY_HOURS: f64 = 4.0;
pub const DEFAULT_STALE_READY_HOURS: f64 = 8.0;
pub const DEFAULT_MISSING_BRIEF_GRACE_HOURS: f64 = 1.0;
pub const DEFAULT_REMIND_COOLDOWN_HOURS: f64 = 6.0;
pub const DEFAULT_ORPHAN_TAKEOVER_HOURS: f64 = 6.0;
pub const NEW_CALLER_EVENT_WINDOW_SECS: i64 = 24 * 3600;
pub const NEW_CALLER_MAX_SEQ_LAG: u64 = 500;
pub const DEFAULT_AGY_STOP_LOOP_WINDOW_SECS: i64 = 180;
pub const AGY_STOP_SAME_INPUT_WINDOW_SECS: i64 = 30 * 60;
pub const DEFAULT_AGY_STOP_MAX_BLOCKS: u64 = 1;
pub const DEFAULT_STALL_PENETRATE_MINUTES: f64 = 30.0;
pub const DEFAULT_STALL_VERIFY_MINUTES: f64 = 30.0;
pub const TITLE_MAX_CHARS: usize = 40;
pub const DEFAULT_MAX_ACTIVE: usize = 32;
pub const DEFAULT_REPO_MAX_ACTIVE: usize = 0;

const UNREAD_ALERT_KINDS: &[&str] = &[
    "delivered",
    "question",
    "rejected",
    "failed",
    "stall_warning",
    "queue_paused",
    "needs_attention",
    "premerge_conflict",
    "premerge_failed",
    "work_ready",
    "work_defer_expired",
    "work_stale",
];

fn kind_label(kind: &str) -> &str {
    match kind {
        "delivered" => "交付",
        "question" => "提问",
        "rejected" => "未通过",
        "failed" => "失败",
        "stall_warning" => "卡住提醒",
        "queue_paused" => "续派暂停",
        "review_started" => "开始审查",
        "review_verdict" => "审查判定",
        "rework_sent" => "退回返工",
        "needs_attention" => "需主控关注",
        "premerge_ready" => "预合并就绪",
        "premerge_conflict" => "预合并冲突",
        "premerge_failed" => "预合并失败",
        "premerge_cache_healed" => "预合并缓存自愈",
        "accept_blocked_mainline" => "主干阻塞",
        "accept_rerun" => "自动重验",
        "adopted" => "接手会话",
        "merge_started" => "开始合入",
        "merge_item" => "合入进度",
        "merge_done" => "合入完成",
        "radar_unchanged" => "侦察未变",
        "radar_done" => "侦察完成",
        "work_ready" => "工作项就绪",
        "work_dispatched" => "工作项自动派发",
        "work_defer_expired" => "暂缓到期",
        "work_stale" => "工作项停滞",
        "owner_drop" => "交接投递",
        other => other,
    }
}

pub use crate::hosts::HookFormat;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EvalMode {
    Check,
    Pending,
}

/// Shared actionable-pending rule (mirrored in `delegate-tui/src/data.rs`):
/// - Counted: unapplied write delivery (non-zero-change, not superseded); questioning run;
///   failed/rejected/error run whose result has not been read (`resultReadAt` empty);
///   read-only `answered` (or zero-change delivery) whose result has not been read.
/// - Excluded: read `answered` / read zero-change / read failed/rejected; `cleaned`;
///   superseded ancestor rounds in a continuation chain; applied; stopped; active runs.
#[allow(clippy::too_many_arguments)]
pub fn is_run_pending_actionable(
    state: &str,
    mode: &str,
    applied: bool,
    cleaned: bool,
    question: bool,
    result_read: bool,
    superseded: bool,
    zero_change: bool,
) -> bool {
    if superseded || cleaned || state == "cleaned" || applied {
        return false;
    }
    if matches!(
        state,
        "running" | "starting" | "waiting" | "queued" | "scouting" | "stopped" | "blocked_mainline"
    ) {
        return false;
    }
    if question {
        return true;
    }
    if matches!(state, "delivered" | "answered") && mode == "write" {
        return if zero_change { !result_read } else { true };
    }
    !result_read
}

/// Returns `true` when `obj` has been superseded by a continuation run:
/// - a live child exists in `parents` (`parent == rid`), OR
/// - `supersededBy` is non-empty, OR
/// - `repliedBy` or `continuedBy` points to a child that is either absent from `by_id`
///   (merged/cleaned/archived or in another repo) or present in a non-aborted / terminal-converged
///   state (i.e. active, queued, delivered, answered, applied, cleaned, etc. — not a live
///   unapplied/uncleaned `stopped|crashed|malformed|launch_failed` attempt).
pub(crate) fn is_run_superseded_ref(
    obj: &Value,
    rid: &str,
    parents: &HashSet<&str>,
    by_id: &HashMap<String, &Value>,
) -> bool {
    if !rid.is_empty() && parents.contains(rid) {
        return true;
    }
    if !s(obj, "supersededBy").trim().is_empty() {
        return true;
    }
    for key in ["repliedBy", "continuedBy"] {
        let child_id = s(obj, key).trim();
        if !child_id.is_empty()
            && by_id.get(child_id).is_none_or(|child| {
                b(child, "applied")
                    || !s(child, "appliedAt").trim().is_empty()
                    || b(child, "cleaned")
                    || !matches!(
                        s(child, "state"),
                        "stopped" | "crashed" | "malformed" | "launch_failed"
                    )
            })
        {
            return true;
        }
    }
    false
}

/// Count and list actionable pending run IDs from a slice of run status JSON objects
/// using the exact shared rule (used by both `hook pending` and shared fixture tests).
pub fn classify_pending_runs(runs: &[Value]) -> Vec<String> {
    let mut by_id: HashMap<String, &Value> = HashMap::new();
    let mut parents: HashSet<&str> = HashSet::new();
    for obj in runs {
        let rid = s(obj, "run");
        if !rid.is_empty() {
            by_id.insert(rid.to_string(), obj);
        }
        let parent = s(obj, "parent");
        if !parent.is_empty() {
            parents.insert(parent);
        }
    }
    let mut out = Vec::new();
    for obj in runs {
        let rid = s(obj, "run");
        if rid.is_empty() {
            continue;
        }
        let superseded = is_run_superseded_ref(obj, rid, &parents, &by_id);
        let state = s(obj, "state");
        let mode = s(obj, "mode");
        let applied = b(obj, "applied") || !s(obj, "appliedAt").trim().is_empty();
        let cleaned = b(obj, "cleaned") || state == "cleaned";
        let replied = superseded
            || !s(obj, "repliedAt").trim().is_empty()
            || !s(obj, "scoutAdoptedBy").trim().is_empty()
            || b(obj, "scoutAdopted");
        if !s(obj, "scoutAdoptedBy").trim().is_empty() || b(obj, "scoutAdopted") {
            continue;
        }
        let question = b(obj, "question") && !replied;
        let result_read = !s(obj, "resultReadAt").trim().is_empty();
        let zero_change = is_zero_change_delivery_ref(obj, &by_id);
        if is_run_pending_actionable(
            state,
            mode,
            applied,
            cleaned,
            question,
            result_read,
            superseded,
            zero_change,
        ) {
            out.push(rid.to_string());
        }
    }
    out.sort();
    out
}

pub(crate) fn is_zero_change_delivery_ref(obj: &Value, all_by_id: &HashMap<String, &Value>) -> bool {
    if !matches!(s(obj, "state"), "delivered" | "answered") {
        return false;
    }
    if s(obj, "mode") != "write" {
        return false;
    }
    if let Some(files) = obj
        .get("pendingChanges")
        .and_then(|p| p.get("files"))
        .and_then(Value::as_u64)
    {
        return files == 0;
    }
    let cur_changes = obj
        .get("changes")
        .and_then(|c| c.get("files"))
        .and_then(Value::as_u64);
    if cur_changes.is_some_and(|n| n > 0) {
        return false;
    }
    let wt = s(obj, "worktree");
    let mut parent = s(obj, "parent").to_string();
    let mut visited = HashSet::new();
    while !parent.is_empty() && visited.insert(parent.clone()) {
        let Some(anc) = all_by_id.get(&parent) else {
            break;
        };
        if b(anc, "applied") {
            break;
        }
        if !wt.is_empty() && s(anc, "worktree") != wt {
            break;
        }
        if anc
            .get("pendingChanges")
            .and_then(|p| p.get("files"))
            .and_then(Value::as_u64)
            .is_some_and(|n| n > 0)
        {
            return false;
        }
        if anc
            .get("changes")
            .and_then(|c| c.get("files"))
            .and_then(Value::as_u64)
            .is_some_and(|n| n > 0)
        {
            return false;
        }
        parent = s(anc, "parent").to_string();
    }
    if let Some(files) = cur_changes {
        return files == 0;
    }
    if let Some(files) = obj.get("files").and_then(Value::as_array) {
        return files.is_empty();
    }
    false
}

fn is_zero_change_delivery(obj: &Value, all_by_id: &HashMap<String, Value>) -> bool {
    let refs: HashMap<String, &Value> = all_by_id.iter().map(|(k, v)| (k.clone(), v)).collect();
    is_zero_change_delivery_ref(obj, &refs)
}

pub fn clip_title(text: &str, max_chars: usize) -> String {
    let clean = text.replace(['\n', '\r', '\t'], " ");
    let clean = clean.trim();
    if clean.chars().count() <= max_chars {
        return clean.to_string();
    }
    let mut out: String = clean.chars().take(max_chars).collect();
    out.push('…');
    out
}

fn env_nonempty(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn parse_pos_f64_env(name: &str, default: f64) -> f64 {
    env_nonempty(name)
        .and_then(|raw| raw.parse::<f64>().ok())
        .filter(|&v| v > 0.0 && v.is_finite())
        .unwrap_or(default)
}

fn parse_nonneg_usize_env(name: &str) -> Option<usize> {
    env_nonempty(name).and_then(|raw| raw.parse::<usize>().ok())
}

fn bool_or_true_str(v: &Value) -> bool {
    v.as_bool() == Some(true)
        || v.as_str()
            .is_some_and(|st| st.trim().eq_ignore_ascii_case("true"))
}

fn positive_u64(v: &Value) -> bool {
    v.as_u64().is_some_and(|n| n > 0)
        || v.as_i64().is_some_and(|n| n > 0)
        || v.as_str()
            .and_then(|st| st.trim().parse::<u64>().ok())
            .is_some_and(|n| n > 0)
}

/// Entry guards evaluated BEFORE touching disk:
/// - Colleague env (`PI_DELEGATE_ACTIVE`, `DELEGATE_AGENT`, `DELEGATE_RUN_DIR`) -> allow
/// - Unsupported / external host (Cursor, Kilo, or unrecognized foreign payload) -> allow
/// - Loop guard (`stop_hook_active`, `continuationActive`/`continuation_active`, or `executionNum`/`execution_num` > 0) -> allow
/// - `agy` `terminationReason` non-empty and != `"NO_TOOL_CALL"` -> allow
pub fn check_entry_guards(payload: &Value, format: HookFormat) -> Option<&'static str> {
    check_entry_guards_with(payload, format, env_nonempty)
}

fn check_entry_guards_with(
    payload: &Value,
    format: HookFormat,
    get_env: impl Fn(&str) -> Option<String>,
) -> Option<&'static str> {
    if get_env("PI_DELEGATE_ACTIVE").is_some_and(|v| v != "0" && !v.eq_ignore_ascii_case("false"))
        || get_env("DELEGATE_AGENT").is_some()
        || get_env("DELEGATE_RUN_DIR").is_some()
    {
        return Some("colleague");
    }
    match crate::hosts::detect_host_with(payload, &get_env) {
        crate::hosts::DetectedHost::Ignored(_) => return Some("unsupported_host"),
        crate::hosts::DetectedHost::Unknown => {
            if format != HookFormat::Json
                && crate::hosts::payload_has_non_cwd_keys(payload)
                && get_env("DELEGATE_CALLER").is_none()
            {
                return Some("unsupported_host");
            }
        }
        crate::hosts::DetectedHost::Supported(_) => {}
    }
    if bool_or_true_str(&payload["stop_hook_active"])
        || bool_or_true_str(&payload["continuationActive"])
        || bool_or_true_str(&payload["continuation_active"])
        || positive_u64(&payload["executionNum"])
        || positive_u64(&payload["execution_num"])
    {
        return Some("loop");
    }
    let term_reason = s(payload, "terminationReason").trim();
    if !term_reason.is_empty()
        && term_reason != "NO_TOOL_CALL"
        && matches!(format, HookFormat::Agy | HookFormat::Json)
    {
        return Some("termination");
    }
    None
}

/// Caller resolution priority:
/// `DELEGATE_CALLER` > `payload.session_id` / `payload.conversationId` > `CALLER_ENV`.
pub fn resolve_caller(payload: &Value) -> (String, String) {
    resolve_caller_with(payload, env_nonempty)
}

fn resolve_caller_with(
    payload: &Value,
    get_env: impl Fn(&str) -> Option<String>,
) -> (String, String) {
    crate::hosts::resolve_hook_caller_with(payload, get_env)
}

fn norm_path_str(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let p = Path::new(trimmed);
    fs::canonicalize(p)
        .unwrap_or_else(|_| p.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn git_toplevel_pure(path: &str) -> Option<PathBuf> {
    if path.is_empty() {
        return None;
    }
    let p = Path::new(path);
    if !p.is_dir() {
        return None;
    }
    let mut cur = fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    // Step out if inside `.git/...`
    let mut prefix = PathBuf::new();
    let mut inside_git = false;
    for comp in cur.components() {
        if comp.as_os_str() == std::ffi::OsStr::new(".git") {
            inside_git = true;
            break;
        }
        prefix.push(comp);
    }
    if inside_git && !prefix.as_os_str().is_empty() {
        cur = prefix;
    }
    let mut walk: &Path = cur.as_path();
    loop {
        if walk.join(".git").exists() {
            return Some(walk.to_path_buf());
        }
        walk = walk.parent()?;
    }
}

fn repo_from_runs_dir(runs_dir: &Path) -> Option<PathBuf> {
    let comps: Vec<_> = runs_dir.components().collect();
    if comps.len() >= 4 {
        let last3: Vec<String> = comps[comps.len() - 3..]
            .iter()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        if (last3[0] == ".local" && last3[1] == "run")
            && (last3[2] == "delegate" || last3[2] == "pi")
        {
            return runs_dir
                .parent()
                .and_then(Path::parent)
                .and_then(Path::parent)
                .map(Path::to_path_buf);
        }
    }
    None
}

fn load_index_runs(state: &Path) -> HashMap<String, Value> {
    let doc = json(state.join("index.json"));
    let mut out = HashMap::new();
    if let Some(map) = doc["runs"].as_object() {
        for (k, v) in map {
            if v.is_object() {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    out
}

#[derive(Clone, Debug)]
struct DiscoveredRepo {
    repo_root: Option<PathBuf>,
    runs_dir: PathBuf,
    label: String,
    is_current: bool,
}

fn discover_repos(
    state: &Path,
    cache: &Path,
    cwd: &str,
    index_runs: &HashMap<String, Value>,
    current_only: bool,
) -> Vec<DiscoveredRepo> {
    let mut candidates: Vec<(Option<PathBuf>, PathBuf, bool)> = Vec::new();
    let current_repo = git_toplevel_pure(cwd);
    let env_runs = env_nonempty("DELEGATE_RUNS").or_else(|| env_nonempty("PI_DELEGATE_RUNS"));
    if let Some(runs_str) = env_runs {
        let runs_p = PathBuf::from(&runs_str);
        let repo_p = current_repo
            .clone()
            .or_else(|| repo_from_runs_dir(&runs_p))
            .or_else(|| (!cwd.is_empty()).then(|| PathBuf::from(cwd)));
        candidates.push((repo_p, runs_p, true));
    } else if let Some(ref cur) = current_repo {
        candidates.push((
            Some(cur.clone()),
            cur.join(".local").join("run").join("delegate"),
            true,
        ));
    } else if !cwd.is_empty() {
        let p = PathBuf::from(cwd);
        let rd = p.join(".local").join("run").join("delegate");
        if rd.is_dir() {
            candidates.push((Some(p), rd, true));
        }
    }

    if !current_only {
        // 1) Machine repo registry (`state/repos.json`).
        let repos_doc = json(state.join("repos.json"));
        if let Some(map) = repos_doc["repos"].as_object() {
            for entry in map.values() {
                let runs_str = s(entry, "runs");
                if runs_str.is_empty() {
                    continue;
                }
                let runs_p = PathBuf::from(runs_str);
                let repo_str = s(entry, "repo");
                let repo_p = if !repo_str.is_empty() {
                    Some(PathBuf::from(repo_str))
                } else {
                    repo_from_runs_dir(&runs_p)
                };
                candidates.push((repo_p, runs_p, false));
            }
        }
        // 2) Materialized index (`state/index.json`).
        for entry in index_runs.values() {
            let runs_str = s(entry, "runsRoot");
            if runs_str.is_empty() {
                continue;
            }
            let runs_p = PathBuf::from(runs_str);
            let repo_str = s(entry, "repo");
            let repo_p = if !repo_str.is_empty() {
                Some(PathBuf::from(repo_str))
            } else {
                repo_from_runs_dir(&runs_p)
            };
            candidates.push((repo_p, runs_p, false));
        }
        // 3) Live slot files under state_dir.
        if let Ok(rd) = fs::read_dir(state) {
            for ent in rd.flatten() {
                let p = ent.path();
                if p.extension().and_then(|e| e.to_str()) != Some("slot") {
                    continue;
                }
                let raw = read(&p);
                let run_dir = PathBuf::from(raw.trim());
                if !run_dir.join("meta.json").is_file() {
                    continue;
                }
                let Some(runs_p) = run_dir.parent().map(Path::to_path_buf) else {
                    continue;
                };
                let repo_p = repo_from_runs_dir(&runs_p).or_else(|| {
                    let meta = json(run_dir.join("meta.json"));
                    let src = s(&meta["worktree"], "source");
                    let chosen = if !src.is_empty() {
                        src
                    } else if !s(&meta, "top").is_empty() {
                        s(&meta, "top")
                    } else {
                        s(&meta, "workdir")
                    };
                    (!chosen.is_empty()).then(|| PathBuf::from(chosen))
                });
                candidates.push((repo_p, runs_p, false));
            }
        }
        // 4) Worktree directories under cache_dir.
        let wt_root = cache.join("worktrees");
        if let Ok(rd) = fs::read_dir(&wt_root) {
            for ent in rd.flatten() {
                let git_file = ent.path().join(".git");
                if !git_file.is_file() {
                    continue;
                }
                let line = read(&git_file);
                if let Some(rest) = line.trim().strip_prefix("gitdir:") {
                    let gitdir = rest.trim();
                    if let Some((repo_part, _)) = gitdir.split_once("/.git/worktrees/") {
                        let repo_p = PathBuf::from(repo_part);
                        let runs_p = repo_p.join(".local").join("run").join("delegate");
                        if runs_p.is_dir() {
                            candidates.push((Some(repo_p), runs_p, false));
                        }
                    }
                }
            }
        }
    }

    let mut dedup: HashMap<PathBuf, (Option<PathBuf>, PathBuf, bool)> = HashMap::new();
    let mut order: Vec<PathBuf> = Vec::new();
    for (repo_p, runs_p, is_cur) in candidates {
        if !runs_p.is_dir() {
            continue;
        }
        let key = fs::canonicalize(&runs_p).unwrap_or_else(|_| runs_p.clone());
        if let Some((prev_repo, _prev_runs, prev_cur)) = dedup.get_mut(&key) {
            if prev_repo.is_none() {
                *prev_repo = repo_p;
            }
            *prev_cur = *prev_cur || is_cur;
        } else {
            dedup.insert(key.clone(), (repo_p, runs_p, is_cur));
            order.push(key);
        }
    }

    let raw_items: Vec<(Option<PathBuf>, PathBuf, bool)> =
        order.into_iter().filter_map(|k| dedup.remove(&k)).collect();
    let mut base_counts: HashMap<String, usize> = HashMap::new();
    for (repo_p, runs_p, _) in &raw_items {
        let base = repo_base_name(repo_p.as_deref(), runs_p);
        *base_counts.entry(base).or_insert(0) += 1;
    }

    raw_items
        .into_iter()
        .map(|(repo_p, runs_p, is_current)| {
            let base = repo_base_name(repo_p.as_deref(), &runs_p);
            let label = if base_counts.get(&base).copied().unwrap_or(0) > 1 {
                if let Some(parent_name) = repo_p
                    .as_deref()
                    .and_then(Path::parent)
                    .and_then(Path::file_name)
                    .and_then(|n| n.to_str())
                    .filter(|s| !s.is_empty())
                {
                    format!("{parent_name}/{base}")
                } else {
                    base
                }
            } else {
                base
            };
            DiscoveredRepo {
                repo_root: repo_p,
                runs_dir: runs_p,
                label,
                is_current,
            }
        })
        .collect()
}

fn repo_base_name(repo_p: Option<&Path>, runs_p: &Path) -> String {
    if let Some(rp) = repo_p {
        if let Some(n) = rp
            .file_name()
            .and_then(|x| x.to_str())
            .filter(|s| !s.is_empty())
        {
            return n.to_string();
        }
    }
    if let Some(n) = runs_p
        .parent()
        .and_then(Path::file_name)
        .and_then(|x| x.to_str())
        .filter(|s| !s.is_empty())
    {
        return n.to_string();
    }
    runs_p.to_string_lossy().into_owned()
}

fn strip_reply_prefixes(name: &str) -> String {
    let mut cur = name.trim();
    loop {
        if cur
            .get(..9)
            .is_some_and(|p| p.eq_ignore_ascii_case("reply to "))
        {
            cur = cur[9..].trim();
        } else {
            break;
        }
    }
    if cur.is_empty() {
        name.to_string()
    } else {
        cur.to_string()
    }
}

fn overlay_sign_status(rdir: &Path, obj: &mut Value) {
    let sign_doc = json(rdir.join("sign.json"));
    let signed_hash = s(&sign_doc, "hash").trim().to_string();
    if signed_hash.is_empty() {
        return;
    }
    let rev_file = json(rdir.join("review.json"));
    let rev = if rev_file.is_object() {
        &rev_file
    } else if obj["review"].is_object() {
        &obj["review"]
    } else {
        return;
    };
    let cur_hash = s(&rev["controllerReview"], "hash").trim().to_string();
    if cur_hash.is_empty() {
        return;
    }
    let valid = signed_hash == cur_hash;
    obj["sign"] = json!({
        "required": true,
        "signed": true,
        "valid": valid,
        "invalidated": !valid,
        "hash": cur_hash,
        "signedHash": signed_hash,
    });
}

fn overlay_index_meta(cand: &mut Value, idx_meta: &Value, rdir: Option<&Path>) {
    if !idx_meta.is_object() {
        return;
    }
    for key in [
        "parent",
        "caller",
        "resultReadAt",
        "appliedAt",
        "repliedAt",
        "repliedBy",
        "continuedBy",
        "supersededBy",
        "scoutAdoptedBy",
        "workClosedAt",
    ] {
        let val = s(idx_meta, key).trim();
        if !val.is_empty() && s(cand, key).trim().is_empty() {
            cand[key] = json!(val);
        }
    }
    let applied_marker = rdir.is_some_and(crate::runs::is_applied_marker);
    let gen_pending = rdir.is_some_and(|d| d.join(".generate-pending").exists());
    if applied_marker
        || (!gen_pending && (b(idx_meta, "appliedCleaned") || !s(cand, "appliedAt").trim().is_empty()))
    {
        cand["applied"] = json!(true);
    }
}

fn read_run_snapshot(rdir: &Path, now: i64) -> Option<Value> {
    let meta = json(rdir.join("meta.json"));
    if !meta.is_object() {
        return None;
    }
    let rid = {
        let r = s(&meta, "run");
        if !r.is_empty() {
            r.to_string()
        } else {
            rdir.file_name()
                .and_then(|x| x.to_str())
                .unwrap_or("")
                .to_string()
        }
    };
    if rid.is_empty() {
        return None;
    }
    let name = {
        let n = s(&meta, "name");
        if !n.is_empty() {
            n.to_string()
        } else {
            rid.clone()
        }
    };
    let mode = s(&meta, "mode").to_string();
    let parent = s(&meta, "parent").to_string();
    let summary = json(rdir.join("summary.json"));
    let exit_file = rdir.join("exit_code");
    let st = if exit_file.is_file() {
        let ss = s(&summary, "state");
        if !ss.is_empty() {
            ss.to_string()
        } else {
            let code = read(&exit_file).trim().to_string();
            if code == "0" {
                if mode == "write" {
                    "delivered".to_string()
                } else {
                    "answered".to_string()
                }
            } else {
                "failed".to_string()
            }
        }
    } else {
        let mut alive = false;
        for pf in [rdir.join("pid"), rdir.join("agent.pid")] {
            if pf.is_file() {
                if let Ok(pid) = read(&pf).trim().parse::<i32>() {
                    if pid_alive(pid) {
                        alive = true;
                        break;
                    }
                }
            }
        }
        if alive {
            if rdir.join(".scouting").exists() {
                "scouting".to_string()
            } else if rdir.join(".waiting").exists() {
                "waiting".to_string()
            } else {
                "running".to_string()
            }
        } else {
            let mut launch_alive = false;
            let mut launch_dead = false;
            if !rdir.join("pid").is_file() {
                for pf in [rdir.join("launch.pid"), rdir.join("supervisor.pid")] {
                    if pf.is_file() {
                        if let Ok(pid) = read(&pf).trim().parse::<i32>() {
                            if pid_alive(pid) {
                                launch_alive = true;
                                break;
                            }
                            launch_dead = true;
                        }
                    }
                }
            }
            if launch_alive {
                if rdir.join(".scouting").exists() {
                    "scouting".to_string()
                } else if rdir.join(".waiting").exists() {
                    "waiting".to_string()
                } else {
                    "starting".to_string()
                }
            } else if launch_dead {
                "launch_failed".to_string()
            } else if rdir.join(".scouting").exists() {
                "scouting".to_string()
            } else if rdir.join(".waiting").exists() {
                "waiting".to_string()
            } else {
                let started_ep = meta["startedEpoch"].as_f64().unwrap_or(0.0);
                if started_ep > 0.0 && (now as f64 - started_ep) < 10.0 {
                    "starting".to_string()
                } else {
                    "crashed".to_string()
                }
            }
        }
    };

    let is_applied = crate::runs::is_applied_marker(rdir)
        || ((rdir.join(".applied-cleaned").exists()
            || !s(&meta, "appliedAt").trim().is_empty())
            && !rdir.join(".generate-pending").exists());

    let wt_path = s(&meta["worktree"], "path").to_string();
    let pm = json(rdir.join("premerge.json"));
    let rev_file = json(rdir.join("review.json"));
    let rev = if rev_file.is_object() {
        rev_file
    } else if summary["review"].is_object() {
        summary["review"].clone()
    } else {
        Value::Null
    };

    let mut obj = json!({
        "run": rid,
        "name": name,
        "chainName": strip_reply_prefixes(&name),
        "state": st,
        "mode": mode,
        "parent": parent,
        "caller": s(&meta, "caller").trim(),
        "applied": is_applied,
        "cleaned": false,
        "question": b(&summary, "question") && s(&meta, "workClosedAt").trim().is_empty(),
        "worktree": wt_path,
        "dir": rdir.to_string_lossy(),
    });
    for mkey in [
        "resultReadAt",
        "appliedAt",
        "repliedAt",
        "repliedBy",
        "continuedBy",
        "supersededBy",
        "scoutAdoptedBy",
        "workClosedAt",
        "startedAt",
        "workId",
        "netBase",
        "top",
    ] {
        let mval = s(&meta, mkey).trim();
        if !mval.is_empty() {
            obj[mkey] = json!(mval);
        }
    }
    if s(&obj, "supersededBy").trim().is_empty() && rdir.join(".applied").is_file() {
        let sb = s(&json(rdir.join(".applied")), "supersededBy").trim().to_string();
        if !sb.is_empty() {
            obj["supersededBy"] = json!(sb);
        }
    }
    if let Some(ep) = meta["startedEpoch"].as_f64() {
        obj["startedEpoch"] = json!(ep);
    }
    let fin_at = s(&summary, "finishedAt").trim();
    if !fin_at.is_empty() {
        obj["finishedAt"] = json!(fin_at);
    }
    if summary["pendingChanges"].is_object() {
        obj["pendingChanges"] = summary["pendingChanges"].clone();
    }
    if summary["changes"].is_object() {
        obj["changes"] = summary["changes"].clone();
    }
    if summary["files"].is_array() {
        obj["files"] = summary["files"].clone();
    }
    if b(&meta, "isMerge") {
        obj["isMerge"] = json!(true);
        if meta["merge"].is_object() {
            obj["merge"] = meta["merge"].clone();
        }
    }
    if pm.is_object() {
        obj["premerge"] = pm;
    }
    if rev.is_object() {
        obj["review"] = rev;
    }
    overlay_sign_status(rdir, &mut obj);

    if st == "delivered" && mode == "write" && !is_applied {
        let rev_verdict = s(&obj["review"], "verdict");
        let next = if rev_verdict == crate::review::REVIEW_VERDICT_ENV_ERROR
            || b(&obj["review"], "envError")
        {
            format!("card {rid}")
        } else if rev_verdict == "NEEDS_CONTROLLER" {
            format!("review {rid}")
        } else {
            format!("apply {rid}")
        };
        obj["next"] = json!(next);
    }
    Some(obj)
}

fn fetch_status(runs_dir: &Path, index_runs: &HashMap<String, Value>, now: i64) -> Vec<Value> {
    let Ok(rd) = fs::read_dir(runs_dir) else {
        return Vec::new();
    };
    let mut actual_dirs = Vec::new();
    for ent in rd.flatten() {
        let p = ent.path();
        if p.is_dir() && p.join("meta.json").is_file() {
            actual_dirs.push(fs::canonicalize(&p).unwrap_or(p));
        }
    }
    if actual_dirs.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::with_capacity(actual_dirs.len());
    for rdir in actual_dirs {
        let key = rdir.to_string_lossy().into_owned();
        let mut st_obj: Option<Value> = None;
        if let Some(entry) = index_runs.get(&key) {
            if entry["status"].is_object() {
                let mut cand = entry["status"].clone();
                let st = s(&cand, "state").to_string();
                let mut stale = false;
                if matches!(st.as_str(), "running" | "starting" | "waiting" | "queued" | "scouting") {
                    if rdir.join("exit_code").is_file() {
                        stale = true;
                    } else {
                        let pf = rdir.join("pid");
                        if pf.is_file() {
                            match read(&pf).trim().parse::<i32>() {
                                Ok(pid) if pid_alive(pid) => {}
                                _ => stale = true,
                            }
                        } else {
                            let mut any_launch_alive = false;
                            for lpf in [rdir.join("launch.pid"), rdir.join("supervisor.pid")] {
                                if lpf.is_file() {
                                    if let Ok(pid) = read(&lpf).trim().parse::<i32>() {
                                        if pid_alive(pid) {
                                            any_launch_alive = true;
                                            break;
                                        }
                                    }
                                    stale = true;
                                }
                            }
                            if any_launch_alive {
                                stale = false;
                            }
                        }
                    }
                } else {
                    let has_applied_marker = crate::runs::is_applied_marker(&rdir)
                        || (rdir.join(".applied-cleaned").exists()
                            && !rdir.join(".generate-pending").exists());
                    if has_applied_marker && !b(&cand, "applied") {
                        stale = true;
                    }
                }
                if !stale {
                    if s(&cand, "dir").is_empty() {
                        cand["dir"] = json!(key);
                    }
                    overlay_index_meta(&mut cand, &entry["meta"], Some(&rdir));
                    let pm = json(rdir.join("premerge.json"));
                    if pm.is_object() {
                        cand["premerge"] = pm;
                    }
                    overlay_sign_status(&rdir, &mut cand);
                    if matches!(st.as_str(), "running" | "starting" | "waiting" | "queued" | "scouting")
                    {
                        let need_meta = !b(&cand, "isMerge")
                            || s(&cand, "parent").trim().is_empty()
                            || s(&cand, "caller").trim().is_empty()
                            || s(&cand, "workId").trim().is_empty();
                        if need_meta {
                            let meta = json(rdir.join("meta.json"));
                            if meta.is_object() {
                                if !b(&cand, "isMerge") && b(&meta, "isMerge") {
                                    cand["isMerge"] = json!(true);
                                    if meta["merge"].is_object() {
                                        cand["merge"] = meta["merge"].clone();
                                    }
                                }
                                for key in ["parent", "caller", "workId"] {
                                    let val = s(&meta, key).trim();
                                    if !val.is_empty() && s(&cand, key).trim().is_empty() {
                                        cand[key] = json!(val);
                                    }
                                }
                            }
                        }
                    }
                    st_obj = Some(cand);
                }
            }
        }
        let obj = st_obj.or_else(|| read_run_snapshot(&rdir, now));
        if let Some(v) = obj {
            if !s(&v, "run").is_empty() {
                out.push(v);
            }
        }
    }
    out
}

fn split_cmdline(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for ch in line.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && !in_single {
            escaped = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            continue;
        }
        if ch.is_whitespace() && !in_single && !in_double {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(ch);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn list_processes() -> Vec<(Vec<String>, Option<PathBuf>)> {
    if let Ok(raw) = env::var("DELEGATE_STOP_HOOK_PROCS") {
        return raw
            .lines()
            .map(str::trim)
            .filter(|ln| !ln.is_empty())
            .map(|ln| (split_cmdline(ln), None))
            .collect();
    }
    let proc_dir = Path::new("/proc");
    if !proc_dir.is_dir() {
        return Vec::new();
    }
    let my_pid = std::process::id();
    let mut procs = Vec::new();
    let Ok(rd) = fs::read_dir(proc_dir) else {
        return Vec::new();
    };
    for ent in rd.flatten() {
        let name = ent.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = name_str.parse::<u32>() else {
            continue;
        };
        if pid == my_pid {
            continue;
        }
        let p = ent.path();
        if let Ok(stat_txt) = fs::read_to_string(p.join("stat")) {
            if let Some(rparen) = stat_txt.rfind(')') {
                if stat_txt.as_bytes().get(rparen + 2) == Some(&b'Z') {
                    continue;
                }
            }
        } else {
            continue;
        }
        let Ok(raw) = fs::read(p.join("cmdline")) else {
            continue;
        };
        if raw.is_empty() {
            continue;
        }
        let tokens: Vec<String> = raw
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        if tokens.is_empty() {
            continue;
        }
        let pcwd = fs::read_link(p.join("cwd")).ok();
        procs.push((tokens, pcwd));
    }
    procs
}

fn cwd_in_repo(proc_cwd: Option<&Path>, repo_root: Option<&Path>) -> bool {
    let Some(pcwd) = proc_cwd else {
        return true;
    };
    let Some(rroot) = repo_root else {
        return false;
    };
    let p = fs::canonicalize(pcwd).unwrap_or_else(|_| pcwd.to_path_buf());
    let r = fs::canonicalize(rroot).unwrap_or_else(|_| rroot.to_path_buf());
    p == r || p.starts_with(&r)
}

fn match_delegate_subcmd(tokens: &[String], subcmd: &str) -> Option<Vec<String>> {
    if tokens.is_empty() {
        return None;
    }
    let mut idx = 0usize;
    let first_base = Path::new(&tokens[0])
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(&tokens[0]);
    if first_base == "env" {
        idx = 1;
        while idx < tokens.len() {
            let tok = &tokens[idx];
            if tok == "--" {
                idx += 1;
                break;
            }
            if matches!(tok.as_str(), "-u" | "-C" | "-S") {
                idx += 2;
                continue;
            }
            if tok.starts_with('-') || tok.contains('=') {
                idx += 1;
                continue;
            }
            break;
        }
    }
    let cmd = tokens.get(idx)?;
    let base = Path::new(cmd)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(cmd);
    if base != "delegate" {
        return None;
    }
    idx += 1;
    while tokens.get(idx).is_some_and(|t| t.starts_with('-')) {
        idx += 1;
    }
    if tokens.get(idx).map(String::as_str) == Some(subcmd) {
        Some(tokens[idx + 1..].to_vec())
    } else {
        None
    }
}

fn get_run_caller(obj: &mut Value) -> String {
    let raw = s(obj, "caller").trim();
    if !raw.is_empty() {
        return raw.to_string();
    }
    let rdir = s(obj, "dir").to_string();
    if !rdir.is_empty() {
        let meta = json(Path::new(&rdir).join("meta.json"));
        let val = s(&meta, "caller").trim().to_string();
        if !val.is_empty() {
            obj["caller"] = json!(val);
            return val;
        }
    }
    String::new()
}

fn get_run_caller_readonly(obj: &Value) -> String {
    let raw = s(obj, "caller").trim();
    if !raw.is_empty() {
        return raw.to_string();
    }
    let rdir = s(obj, "dir");
    if !rdir.is_empty() {
        let meta = json(Path::new(rdir).join("meta.json"));
        let val = s(&meta, "caller").trim();
        if !val.is_empty() {
            return val.to_string();
        }
    }
    String::new()
}

fn run_belongs_to_scope(obj: &Value, caller_id: &str) -> bool {
    let run_caller = get_run_caller_readonly(obj);
    crate::runs::run_belongs_to_session(&run_caller, caller_id)
}

fn touch_caller_session_for(
    state: &Path,
    caller_id: &str,
    caller_source: &str,
    cwd: &str,
    now: i64,
    write_disk: bool,
) -> (Option<(u32, u64)>, String, String) {
    let source_opt = (!caller_source.is_empty()).then_some(caller_source);
    let harness = find_session_harness_pid(source_opt);
    let mut harness_pt = harness.map(|(p, t, _)| (p, t));
    let mut cur_tty = current_terminal_id(harness.map_or(0, |(_, _, tty)| tty)).unwrap_or_default();
    let mut cur_cwd = norm_path_str(cwd);
    if caller_id.is_empty() || !write_disk {
        return (harness_pt, cur_tty, cur_cwd);
    }
    let path = state.join("sessions.json");
    let mut doc = json(&path);
    if !doc.is_object() {
        return (harness_pt, cur_tty, cur_cwd);
    }
    let cutoff = now - 14 * 86_400;
    let mut updated = false;
    if let Some(map) = doc.as_object_mut() {
        // NEVER register a brand-new session from Stop hook: only refresh sessions
        // that have already invoked delegate, so stranger sessions stay outside
        // cross-session penetration/takeover scope.
        let Some(prev) = map.get(caller_id).cloned() else {
            return (harness_pt, cur_tty, cur_cwd);
        };
        let mut rec = json!({
            "lastSeenAt": format_epoch(now, false, "%Y-%m-%dT%H:%M:%SZ"),
        });
        if let Some((pid, ticks, _)) = harness {
            rec["pid"] = json!(pid);
            rec["startTicks"] = json!(ticks);
        } else if let Some(prev_pid) = prev["pid"]
            .as_u64()
            .filter(|&p| p > 0 && p <= u32::MAX as u64)
        {
            let prev_ticks = prev["startTicks"].as_u64();
            if pid_alive_with_ticks(prev_pid as u32, prev_ticks) {
                rec["pid"] = json!(prev_pid);
                if let Some(t) = prev_ticks {
                    rec["startTicks"] = json!(t);
                    if harness_pt.is_none() {
                        harness_pt = Some((prev_pid as u32, t));
                    }
                }
            }
        }
        if !cur_tty.is_empty() {
            rec["tty"] = json!(cur_tty);
        } else {
            let prev_tty = s(&prev, "tty").trim();
            if !prev_tty.is_empty() {
                rec["tty"] = json!(prev_tty);
                cur_tty = prev_tty.to_string();
            }
        }
        let prev_cwd = s(&prev, "cwd").trim();
        let mut prev_repos = strings(&prev["repos"]);
        // Legacy sessions.json entries only stored `cwd` (no `repos`). Migrate the
        // previous `cwd` into `repos` BEFORE updating `rec["cwd"] = cur_cwd`, so
        // refreshing `lastSeenAt` in a new unrelated repo never overwrites the
        // original repo or grants cross-session scope to `cur_cwd`.
        if prev_repos.is_empty() && !prev_cwd.is_empty() {
            let migrated = git_toplevel_pure(prev_cwd)
                .map(|p| norm_path_str(&p.to_string_lossy()))
                .unwrap_or_else(|| norm_path_str(prev_cwd));
            if !migrated.is_empty() {
                prev_repos.push(migrated);
            }
        }
        if !cur_cwd.is_empty() {
            rec["cwd"] = json!(cur_cwd);
        } else if !prev_cwd.is_empty() {
            let nc = norm_path_str(prev_cwd);
            rec["cwd"] = json!(nc);
            cur_cwd = nc;
        }
        if !prev_repos.is_empty() {
            rec["repos"] = json!(prev_repos);
        }
        map.insert(caller_id.to_string(), rec);
        map.retain(|k, v| {
            k == caller_id || iso_epoch(s(v, "lastSeenAt")).is_none_or(|ts| ts >= cutoff)
        });
        updated = true;
    }
    if updated {
        let _ = write_json(&path, &doc);
    }
    (harness_pt, cur_tty, cur_cwd)
}

fn find_alive_callers_in_proc(target_callers: &HashSet<String>) -> HashSet<String> {
    let mut found = HashSet::new();
    if target_callers.is_empty() {
        return found;
    }
    let proc_dir = Path::new("/proc");
    if !proc_dir.is_dir() {
        return found;
    }
    let my_pid = std::process::id();
    let my_uid = unsafe { libc::getuid() };
    let env_prefixes: Vec<Vec<u8>> = CALLER_ENV
        .iter()
        .map(|k| format!("{k}=").into_bytes())
        .collect();
    let target_bytes: HashMap<Vec<u8>, String> = target_callers
        .iter()
        .filter(|c| !c.is_empty())
        .map(|c| (c.as_bytes().to_vec(), c.clone()))
        .collect();
    if target_bytes.is_empty() {
        return found;
    }
    let Ok(rd) = fs::read_dir(proc_dir) else {
        return found;
    };
    for ent in rd.flatten() {
        let name = ent.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = name_str.parse::<u32>() else {
            continue;
        };
        if pid == my_pid {
            continue;
        }
        let p = ent.path();
        let Ok(md) = fs::metadata(&p) else {
            continue;
        };
        if md.uid() != my_uid {
            continue;
        }
        if let Ok(stat_txt) = fs::read_to_string(p.join("stat")) {
            if let Some(rparen) = stat_txt.rfind(')') {
                if stat_txt.as_bytes().get(rparen + 2) == Some(&b'Z') {
                    continue;
                }
            }
        } else {
            continue;
        }
        if let Ok(env_raw) = fs::read(p.join("environ")) {
            for item in env_raw.split(|&b| b == 0) {
                for pfx in &env_prefixes {
                    if let Some(rest) = item.strip_prefix(pfx.as_slice()) {
                        let trimmed = trim_ascii_bytes(rest);
                        if let Some(matched) = target_bytes.get(trimmed) {
                            found.insert(matched.clone());
                            if found.len() == target_callers.len() {
                                return found;
                            }
                        }
                    }
                }
            }
        }
        if let Ok(cmd_raw) = fs::read(p.join("cmdline")) {
            let toks: Vec<&[u8]> = cmd_raw
                .split(|&b| b == 0)
                .filter(|t| !t.is_empty())
                .collect();
            for i in 0..toks.len() {
                if (toks[i] == b"--session-id" || toks[i] == b"--resume") && i + 1 < toks.len() {
                    let trimmed = trim_ascii_bytes(toks[i + 1]);
                    if let Some(matched) = target_bytes.get(trimmed) {
                        found.insert(matched.clone());
                        if found.len() == target_callers.len() {
                            return found;
                        }
                    }
                }
            }
        }
    }
    found
}

fn trim_ascii_bytes(b: &[u8]) -> &[u8] {
    let start = b
        .iter()
        .position(|c| !c.is_ascii_whitespace())
        .unwrap_or(b.len());
    let end = b
        .iter()
        .rposition(|c| !c.is_ascii_whitespace())
        .map_or(start, |i| i + 1);
    &b[start..end]
}

fn get_run_unclaimed_ts(obj: &Value) -> Option<i64> {
    let st = s(obj, "state");
    let is_active = matches!(st, "running" | "starting" | "waiting" | "queued" | "scouting");
    if !is_active {
        if let Some(fin) = iso_epoch(s(obj, "finishedAt")) {
            return Some(fin);
        }
        let rdir = s(obj, "dir");
        if !rdir.is_empty() {
            let summary = json(Path::new(rdir).join("summary.json"));
            if let Some(fin) = iso_epoch(s(&summary, "finishedAt")) {
                return Some(fin);
            }
        }
    }
    if let Some(st_at) = iso_epoch(s(obj, "startedAt")) {
        return Some(st_at);
    }
    if let Some(ep) = obj["startedEpoch"].as_f64().filter(|&v| v > 0.0) {
        return Some(ep as i64);
    }
    let rdir = s(obj, "dir");
    if !rdir.is_empty() {
        let meta = json(Path::new(rdir).join("meta.json"));
        if let Some(st_at) = iso_epoch(s(&meta, "startedAt")) {
            return Some(st_at);
        }
        if let Some(ep) = meta["startedEpoch"].as_f64().filter(|&v| v > 0.0) {
            return Some(ep as i64);
        }
    }
    None
}

struct CallerLivenessChecker {
    cursors_doc: Value,
    sessions: serde_json::Map<String, Value>,
    now: i64,
    orphan_secs: f64,
    cur_caller: String,
    cur_harness: Option<(u32, u64)>,
    cur_tty: String,
    cur_cwd: String,
    alive_cache: HashMap<String, bool>,
    proc_checked: HashSet<String>,
    proc_alive: HashSet<String>,
}

impl CallerLivenessChecker {
    #[allow(clippy::too_many_arguments)]
    fn new(
        state: &Path,
        cursors_doc: Value,
        now: i64,
        orphan_secs: f64,
        cur_caller: String,
        cur_harness: Option<(u32, u64)>,
        cur_tty: String,
        cur_cwd: String,
    ) -> Self {
        let sessions_val = json(state.join("sessions.json"));
        let sessions = sessions_val.as_object().cloned().unwrap_or_default();
        Self {
            cursors_doc,
            sessions,
            now,
            orphan_secs,
            cur_caller,
            cur_harness,
            cur_tty,
            cur_cwd: norm_path_str(&cur_cwd),
            alive_cache: HashMap::new(),
            proc_checked: HashSet::new(),
            proc_alive: HashSet::new(),
        }
    }

    fn check_proc(&mut self, caller: &str) -> bool {
        if !self.proc_checked.contains(caller) {
            let mut set = HashSet::new();
            set.insert(caller.to_string());
            let found = find_alive_callers_in_proc(&set);
            self.proc_checked.insert(caller.to_string());
            self.proc_alive.extend(found);
        }
        self.proc_alive.contains(caller)
    }

    fn is_superseded_same_harness(&self, orig_caller: &str, rec: &Value) -> bool {
        let Some(pid) = rec["pid"]
            .as_u64()
            .filter(|&p| p > 0 && p <= u32::MAX as u64)
        else {
            return false;
        };
        let pid_u32 = pid as u32;
        let ticks = rec["startTicks"].as_u64();
        if let Some((hp, ht)) = self.cur_harness {
            if !self.cur_caller.is_empty()
                && self.cur_caller != orig_caller
                && hp == pid_u32
                && ticks.is_none_or(|t| t == ht)
            {
                return true;
            }
        }
        let orig_ts = iso_epoch(s(rec, "lastSeenAt"));
        for (other_id, other_rec) in &self.sessions {
            if other_id == orig_caller || !other_rec.is_object() {
                continue;
            }
            if other_rec["pid"].as_u64() != Some(pid) {
                continue;
            }
            let other_ticks = other_rec["startTicks"].as_u64();
            if let (Some(t1), Some(t2)) = (ticks, other_ticks) {
                if t1 != t2 {
                    continue;
                }
            }
            if other_id == &self.cur_caller {
                return true;
            }
            if let Some(other_ts) = iso_epoch(s(other_rec, "lastSeenAt")) {
                if orig_ts.is_none_or(|ots| other_ts > ots) {
                    return true;
                }
            }
        }
        false
    }

    fn is_alive(&mut self, orig_caller: &str) -> bool {
        if orig_caller.is_empty() {
            return false;
        }
        if let Some(&cached) = self.alive_cache.get(orig_caller) {
            return cached;
        }
        let mut alive = false;
        let mut has_recorded_pid = false;
        let mut superseded = false;
        let rec_opt = self.sessions.get(orig_caller).cloned();
        if let Some(ref rec) = rec_opt {
            if let Some(pid) = rec["pid"]
                .as_u64()
                .filter(|&p| p > 0 && p <= u32::MAX as u64)
            {
                has_recorded_pid = true;
                if self.is_superseded_same_harness(orig_caller, rec) {
                    superseded = true;
                } else if pid_alive_with_ticks(pid as u32, rec["startTicks"].as_u64()) {
                    alive = true;
                }
            }
        }
        if !alive && !superseded && self.check_proc(orig_caller) {
            alive = true;
        }
        if !alive && !has_recorded_pid {
            let mut last_ts: Option<i64> =
                rec_opt.as_ref().and_then(|r| iso_epoch(s(r, "lastSeenAt")));
            if let Some(cts) = self.cursors_doc["callers"]
                .get(orig_caller)
                .and_then(|c| iso_epoch(s(c, "updatedAt")))
            {
                if last_ts.is_none_or(|lt| cts > lt) {
                    last_ts = Some(cts);
                }
            }
            if let Some(lt) = last_ts {
                if ((self.now - lt) as f64) < self.orphan_secs {
                    alive = true;
                }
            }
        }
        self.alive_cache.insert(orig_caller.to_string(), alive);
        alive
    }

    fn same_terminal(&self, orig_caller: &str) -> bool {
        let Some(rec) = self.sessions.get(orig_caller) else {
            return false;
        };
        if let (Some((hp, ht)), Some(pid)) = (
            self.cur_harness,
            rec["pid"]
                .as_u64()
                .filter(|&p| p > 0 && p <= u32::MAX as u64),
        ) {
            let ticks = rec["startTicks"].as_u64();
            if hp == pid as u32 && ticks.is_none_or(|t| t == ht) {
                return true;
            }
        }
        if !self.cur_tty.is_empty() {
            let orig_tty = s(rec, "tty").trim();
            if !orig_tty.is_empty() && orig_tty == self.cur_tty {
                return true;
            }
        }
        false
    }

    fn same_cwd(&self, orig_caller: &str) -> bool {
        if self.cur_cwd.is_empty() {
            return false;
        }
        let Some(rec) = self.sessions.get(orig_caller) else {
            return false;
        };
        let orig_cwd = norm_path_str(s(rec, "cwd"));
        !orig_cwd.is_empty() && orig_cwd == self.cur_cwd
    }

    fn same_terminal_or_cwd(&self, orig_caller: &str) -> bool {
        self.same_terminal(orig_caller) || self.same_cwd(orig_caller)
    }

    fn is_adoptable(&mut self, orig_caller: &str) -> bool {
        if self.cur_caller.is_empty() || orig_caller.is_empty() || orig_caller == self.cur_caller {
            return false;
        }
        if self.is_alive(orig_caller) {
            return false;
        }
        self.same_terminal_or_cwd(orig_caller)
    }

    fn can_takeover(&mut self, orig_caller: &str, unclaimed_since_ts: Option<i64>) -> bool {
        if orig_caller.is_empty() {
            return true;
        }
        if self.is_alive(orig_caller) {
            return false;
        }
        match unclaimed_since_ts {
            None => true,
            Some(ts) => ((self.now - ts) as f64) >= self.orphan_secs,
        }
    }
}

/// Shared caller liveness check backed by `<state>/sessions.json`, `<state>/cursors.json`,
/// `/proc`, and `DELEGATE_ORPHAN_TAKEOVER_HOURS` (same predicate used by the Stop hook).
pub(crate) fn is_caller_alive_in_at(
    state: &Path,
    orig_caller: &str,
    now: i64,
    cur_caller: &str,
    cur_harness: Option<(u32, u64)>,
) -> bool {
    if orig_caller.is_empty() {
        return false;
    }
    let orphan_secs = parse_pos_f64_env(
        "DELEGATE_ORPHAN_TAKEOVER_HOURS",
        DEFAULT_ORPHAN_TAKEOVER_HOURS,
    ) * 3600.0;
    let cursors_doc = json(state.join("cursors.json"));
    let mut checker = CallerLivenessChecker::new(
        state,
        cursors_doc,
        now,
        orphan_secs,
        cur_caller.to_string(),
        cur_harness,
        String::new(),
        String::new(),
    );
    checker.is_alive(orig_caller)
}

pub(crate) fn is_caller_alive_in(state: &Path, orig_caller: &str) -> bool {
    let (cur_caller, cur_source) = caller_source()
        .map(|(id, src)| (id, src.to_string()))
        .unwrap_or_default();
    let cur_harness =
        find_session_harness_pid((!cur_source.is_empty()).then_some(cur_source.as_str()))
            .map(|(p, t, _)| (p, t));
    is_caller_alive_in_at(state, orig_caller, epoch() as i64, &cur_caller, cur_harness)
}

fn read_locked_inodes() -> Option<HashSet<(u32, u32, u64)>> {
    let txt = fs::read_to_string("/proc/locks").ok()?;
    let mut inodes = HashSet::new();
    for line in txt.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 6 || fields[1] == "->" {
            continue;
        }
        let parts: Vec<&str> = fields[5].split(':').collect();
        if parts.len() != 3 {
            continue;
        }
        let (Ok(maj), Ok(min), Ok(ino)) = (
            u32::from_str_radix(parts[0], 16),
            u32::from_str_radix(parts[1], 16),
            parts[2].parse::<u64>(),
        ) else {
            continue;
        };
        inodes.insert((maj, min, ino));
    }
    Some(inodes)
}

fn has_active_waiter_lock(
    run_dir: Option<&Path>,
    locked_inodes: Option<&HashSet<(u32, u32, u64)>>,
) -> bool {
    let Some(rdir) = run_dir else {
        return false;
    };
    for name in ["waiter.lock", "waiter-attach.lock"] {
        let lock_path = rdir.join(name);
        if !lock_path.is_file() {
            continue;
        }
        let Ok(md) = fs::metadata(&lock_path) else {
            continue;
        };
        if let Some(inodes) = locked_inodes {
            let dev = md.dev();
            let maj = libc::major(dev) as u32;
            let min = libc::minor(dev) as u32;
            if inodes.contains(&(maj, min, md.ino())) {
                return true;
            }
            continue;
        }
        if read(&lock_path)
            .lines()
            .filter_map(|line| line.trim().parse::<i32>().ok())
            .any(|pid| pid > 0 && pid_alive(pid))
        {
            return true;
        }
    }
    false
}

fn active_waiters(procs: &[(Vec<String>, Option<PathBuf>)]) -> Vec<(Vec<String>, Option<PathBuf>)> {
    if let Ok(raw) = env::var("DELEGATE_STOP_HOOK_WAITERS") {
        let mut out = Vec::new();
        for ln in raw.lines().map(str::trim).filter(|l| !l.is_empty()) {
            if let Some(args) = match_delegate_subcmd(&split_cmdline(ln), "wait") {
                out.push((args, None));
            }
        }
        return out;
    }
    let mut out = Vec::new();
    for (argv, pcwd) in procs {
        if let Some(args) = match_delegate_subcmd(argv, "wait") {
            out.push((args, pcwd.clone()));
        }
    }
    out
}

fn extract_positional_targets(args: &[String], value_flags: &[&str]) -> Vec<String> {
    let mut pos = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        if tok == "--" {
            pos.extend(args[i + 1..].iter().cloned());
            break;
        }
        if value_flags.contains(&tok.as_str()) {
            i += 2;
            continue;
        }
        if tok.starts_with('-') {
            i += 1;
            continue;
        }
        pos.push(tok.clone());
        i += 1;
    }
    pos
}

fn run_matches_target(rid: &str, obj: &Value, target: &str) -> bool {
    if target.is_empty() {
        return false;
    }
    let name = s(obj, "name");
    let chain = s(obj, "chainName");
    if target == rid || target == name || target == chain {
        return true;
    }
    rid.ends_with(&format!("-{target}")) || (target.len() >= 4 && rid.contains(target))
}

fn waiter_covers_run(
    run_dir: Option<&Path>,
    rid: &str,
    obj: &Value,
    repo_root: Option<&Path>,
    is_current: bool,
    waiters: &[(Vec<String>, Option<PathBuf>)],
    locked_inodes: Option<&HashSet<(u32, u32, u64)>>,
) -> bool {
    if has_active_waiter_lock(run_dir, locked_inodes) {
        return true;
    }
    for (args, pcwd) in waiters {
        if args.iter().any(|a| a == "--machine") {
            return true;
        }
        let targets = extract_positional_targets(args, &["--max", "--since"]);
        if args.iter().any(|a| a == "--since") && targets.is_empty() {
            return true;
        }
        if targets.is_empty() {
            // Untargeted `delegate wait` covers this session's runs across all repos by default;
            // only `--current-repo` restricts coverage to the waiter's own repo.
            if !args.iter().any(|a| a == "--current-repo") {
                return true;
            }
            if pcwd.is_some() {
                if cwd_in_repo(pcwd.as_deref(), repo_root) {
                    return true;
                }
            } else if is_current {
                return true;
            }
        } else if targets.iter().any(|t| run_matches_target(rid, obj, t)) {
            return true;
        }
    }
    false
}

fn active_lane_state(
    state: &Path,
    procs: &[(Vec<String>, Option<PathBuf>)],
) -> (Vec<Option<PathBuf>>, HashSet<String>) {
    let mut gate_cwds: Vec<Option<PathBuf>> = Vec::new();
    for (argv, pcwd) in procs {
        if match_delegate_subcmd(argv, "lane").is_some() {
            gate_cwds.push(pcwd.clone());
        }
    }
    let mut lane_runs = HashSet::new();
    for sub in ["lane", "lane-remote", "lane-remote-light"] {
        let ldir = state.join(sub);
        let Ok(rd) = fs::read_dir(&ldir) else {
            continue;
        };
        for ent in rd.flatten() {
            let p = ent.path();
            if p.extension().and_then(|e| e.to_str()) != Some("ticket") {
                continue;
            }
            let doc = json(&p);
            if !b(&doc, "running") {
                continue;
            }
            let pid = doc["pid"].as_i64().unwrap_or(0) as i32;
            if pid > 0 && !pid_alive(pid) {
                continue;
            }
            let run_val = s(&doc, "run").trim().to_string();
            let label = s(&doc, "label").trim();
            if run_val.is_empty()
                || label.starts_with("premerge-")
                || label.starts_with("merge-")
                || label.starts_with("apply-")
            {
                let tcwd = (pid > 0)
                    .then(|| fs::read_link(format!("/proc/{pid}/cwd")).ok())
                    .flatten();
                gate_cwds.push(tcwd);
            }
            if !run_val.is_empty() {
                if let Some(fname) = Path::new(&run_val).file_name().and_then(|x| x.to_str()) {
                    lane_runs.insert(fname.to_string());
                }
                lane_runs.insert(run_val);
            }
        }
    }
    (gate_cwds, lane_runs)
}

fn is_premerge_running(obj: &Value) -> bool {
    let pm = &obj["premerge"];
    if !pm.is_object() || s(pm, "status") != "running" {
        return false;
    }
    if let Some(wpid) = pm["workerPid"].as_i64().filter(|&p| p > 0) {
        return pid_alive(wpid as i32);
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn is_run_being_handled(
    rid: &str,
    obj: &Value,
    repo_root: Option<&Path>,
    applying_procs: &[(Vec<String>, Option<PathBuf>)],
    merging_procs: &[(Vec<String>, Option<PathBuf>)],
    active_merge_sources: &HashSet<String>,
    gate_cwds: &[Option<PathBuf>],
    lane_runs: &HashSet<String>,
) -> bool {
    if gate_cwds
        .iter()
        .any(|gcwd| cwd_in_repo(gcwd.as_deref(), repo_root))
    {
        return true;
    }
    if lane_runs.contains(rid) || lane_runs.iter().any(|lr| lr.contains(rid)) {
        return true;
    }
    if active_merge_sources.contains(rid) {
        return true;
    }
    if is_premerge_running(obj) {
        return true;
    }
    for (args, pcwd) in applying_procs {
        let targets = extract_positional_targets(args, &["--closes", "--message", "-m", "--work"]);
        if targets.is_empty() {
            if cwd_in_repo(pcwd.as_deref(), repo_root) {
                return true;
            }
        } else if targets.iter().any(|t| {
            ((t == "last" || t == "--all") && cwd_in_repo(pcwd.as_deref(), repo_root))
                || run_matches_target(rid, obj, t)
        }) {
            return true;
        }
    }
    for (args, pcwd) in merging_procs {
        if args.iter().any(|a| a == "--ready") {
            if cwd_in_repo(pcwd.as_deref(), repo_root) {
                return true;
            }
            continue;
        }
        let targets = extract_positional_targets(args, &["--name", "--base"]);
        if targets.is_empty() {
            if cwd_in_repo(pcwd.as_deref(), repo_root) {
                return true;
            }
        } else if targets.iter().any(|t| run_matches_target(rid, obj, t)) {
            return true;
        }
    }
    false
}

fn work_deferred_runs(work_items: &[WorkItem], now: i64) -> (HashSet<String>, HashSet<String>) {
    let mut fresh = HashSet::new();
    let mut expired = HashSet::new();
    for item in work_items {
        if item.state == "done" {
            continue;
        }
        let until_raw = item.defer_until.trim();
        let reason_raw = item.defer_reason.trim();
        if !item.runs.is_empty() {
            if item.state == "deferred" {
                if iso_epoch(until_raw).is_some_and(|ts| ts > now) {
                    for r in &item.runs {
                        fresh.insert(r.clone());
                    }
                } else {
                    for r in &item.runs {
                        expired.insert(r.clone());
                    }
                }
            } else if !reason_raw.is_empty() && until_raw.is_empty() {
                for r in &item.runs {
                    expired.insert(r.clone());
                }
            }
        }
        for (rid, rdef) in &item.run_defers {
            if rid.is_empty() {
                continue;
            }
            if iso_epoch(rdef.until.trim()).is_some_and(|ts| ts > now) {
                fresh.insert(rid.clone());
            } else {
                expired.insert(rid.clone());
            }
        }
    }
    (fresh, expired)
}

fn work_owner_blocked_refs(work_items: &[WorkItem]) -> (HashSet<String>, HashSet<String>) {
    let open_owners = work::open_owner_ids(work_items);
    let mut blocked_wids = HashSet::new();
    let mut blocked_runs = HashSet::new();
    if open_owners.is_empty() {
        return (blocked_wids, blocked_runs);
    }
    for item in work_items {
        if item.state == "done" || item.owner.is_some() {
            continue;
        }
        if work::item_has_open_owner_wait(item, &open_owners) {
            blocked_wids.insert(item.id.clone());
            for r in &item.runs {
                if !r.is_empty() {
                    blocked_runs.insert(r.clone());
                }
            }
        }
    }
    (blocked_wids, blocked_runs)
}

fn resolve_source_repo_for_run(obj: &Value, repo_root: Option<&Path>) -> Option<PathBuf> {
    if let Some(rr) = repo_root {
        if rr.is_dir() {
            return Some(rr.to_path_buf());
        }
    }
    let pms = s(&obj["premerge"], "source").trim();
    if !pms.is_empty() && Path::new(pms).is_dir() {
        return Some(PathBuf::from(pms));
    }
    let rdir_raw = s(obj, "dir").trim();
    if !rdir_raw.is_empty() {
        let meta = json(Path::new(rdir_raw).join("meta.json"));
        let src = s(&meta["worktree"], "source").trim();
        if !src.is_empty() && Path::new(src).is_dir() {
            return Some(PathBuf::from(src));
        }
    }
    let top = s(obj, "top").trim();
    if !top.is_empty() && Path::new(top).is_dir() {
        return Some(PathBuf::from(top));
    }
    None
}

fn git_batch_blobs(source_root: &Path, specs: &[String]) -> Option<Vec<(String, Option<Vec<u8>>)>> {
    if specs.is_empty() {
        return Some(Vec::new());
    }
    let mut cmd = git_command();
    cmd.arg("-C")
        .arg(source_root)
        .args(["cat-file", "--batch"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let mut child = cmd.spawn().ok()?;
    let stdin_data = format!("{}\n", specs.join("\n"));
    if let Some(mut stdin) = child.stdin.take() {
        if stdin.write_all(stdin_data.as_bytes()).is_err() {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
    }
    let output = child.wait_with_output().ok()?;
    if !output.status.success() {
        return None;
    }
    let buf = &output.stdout;
    let mut pos = 0usize;
    let n = buf.len();
    let mut results = Vec::with_capacity(specs.len());
    for _ in specs {
        let nl = buf[pos..].iter().position(|&b| b == b'\n')? + pos;
        let header = &buf[pos..nl];
        pos = nl + 1;
        if header.ends_with(b" missing") {
            results.push(("missing".to_string(), None));
            continue;
        }
        let parts: Vec<&[u8]> = header.split(|&b| b == b' ').collect();
        if parts.len() != 3 {
            return None;
        }
        let obj_type = String::from_utf8_lossy(parts[1]).into_owned();
        let size: usize = std::str::from_utf8(parts[2]).ok()?.parse().ok()?;
        if pos + size > n {
            return None;
        }
        let body = buf[pos..pos + size].to_vec();
        pos += size;
        if pos < n && buf[pos] == b'\n' {
            pos += 1;
        }
        results.push((obj_type, Some(body)));
    }
    Some(results)
}

/// Return true if all of a write run's net changes already appear verbatim in source HEAD.
/// Fast path checks `read_git_head(source_root) == netBase` via pure filesystem reads (zero git calls).
fn is_run_verbatim_in_source_head(
    obj: &Value,
    repo_root: Option<&Path>,
    cache: &mut HashMap<String, bool>,
) -> bool {
    let rid = s(obj, "run").trim().to_string();
    if !rid.is_empty() {
        if let Some(&cached) = cache.get(&rid) {
            return cached;
        }
    }
    let mut store = |val: bool| -> bool {
        if !rid.is_empty() {
            cache.insert(rid.clone(), val);
        }
        val
    };
    if b(obj, "applied") {
        return store(true);
    }
    if s(obj, "mode") != "write" {
        return store(false);
    }
    let rdir_raw = s(obj, "dir").trim();
    if rdir_raw.is_empty() {
        return store(false);
    }
    let rdir = Path::new(rdir_raw);
    let Some(source_root) = resolve_source_repo_for_run(obj, repo_root) else {
        return store(false);
    };

    // Zero-subprocess fast path: if source HEAD has not advanced past `netBase` and no
    // `.sync-base` rebased the worktree, HEAD cannot contain non-empty diffs against itself.
    let net_base = {
        let nb = s(obj, "netBase").trim();
        if !nb.is_empty() {
            nb.to_string()
        } else {
            let meta = json(rdir.join("meta.json"));
            s(&meta, "netBase").trim().to_string()
        }
    };
    if !net_base.is_empty() && !rdir.join(".sync-base").exists() {
        if let Some(cur_head) = read_git_head(&source_root) {
            if cur_head == net_base {
                return store(false);
            }
        }
    }

    let rec = json(rdir.join("changes.json"));
    if !rec.is_object() {
        return store(false);
    }

    if let Some(final_entries) = rec["finalEntries"].as_object().filter(|m| !m.is_empty()) {
        let mut paths = Vec::with_capacity(final_entries.len());
        let mut expected = Vec::with_capacity(final_entries.len());
        for (path, entry) in final_entries {
            if path.is_empty() || !entry.is_object() || s(entry, "mode").is_empty() {
                return store(false);
            }
            paths.push(format!("HEAD:{path}"));
            expected.push(entry);
        }
        let Some(blobs) = git_batch_blobs(&source_root, &paths) else {
            return store(false);
        };
        if blobs.len() != expected.len() {
            return store(false);
        }
        for (entry, (obj_type, content)) in expected.into_iter().zip(blobs) {
            if s(entry, "mode") == "absent" {
                if obj_type != "missing" {
                    return store(false);
                }
                continue;
            }
            let Some(bytes) = content else {
                return store(false);
            };
            if obj_type != "blob" {
                return store(false);
            }
            let Some(exp_size) = entry["size"].as_u64() else {
                return store(false);
            };
            if bytes.len() as u64 != exp_size {
                return store(false);
            }
            let exp_hash = s(entry, "hash");
            let actual_hash = sha1_smol::Sha1::from(&bytes).digest().to_string();
            if actual_hash != exp_hash {
                return store(false);
            }
        }
        return store(true);
    }

    // Fallback for records without `finalEntries`: compare `after` tree blobs against `HEAD`.
    let after_tree = s(&rec, "after").trim();
    if let Some(raw_changes) = rec["changes"]
        .as_array()
        .filter(|a| !a.is_empty() && !after_tree.is_empty())
    {
        let mut paths = Vec::with_capacity(raw_changes.len());
        for ch in raw_changes {
            if !ch.is_object() || b(ch, "large") || b(ch, "submodule") {
                return store(false);
            }
            let p = s(ch, "path").trim();
            if p.is_empty() {
                return store(false);
            }
            paths.push(p.to_string());
        }
        let mut specs = Vec::with_capacity(paths.len() * 2);
        for p in &paths {
            specs.push(format!("{after_tree}:{p}"));
        }
        for p in &paths {
            specs.push(format!("HEAD:{p}"));
        }
        let Some(blobs) = git_batch_blobs(&source_root, &specs) else {
            return store(false);
        };
        if blobs.len() != specs.len() {
            return store(false);
        }
        let half = paths.len();
        for i in 0..half {
            if blobs[i] != blobs[half + i] {
                return store(false);
            }
        }
        return store(true);
    }

    store(false)
}

fn load_queue_items_by_name(state: &Path) -> Option<HashMap<String, Vec<Value>>> {
    let doc = json(state.join("dag-queue.json"));
    let items = doc["items"].as_array()?;
    let mut by_name: HashMap<String, Vec<Value>> = HashMap::new();
    for item in items {
        let name = s(item, "name").trim();
        if !name.is_empty() {
            by_name
                .entry(name.to_string())
                .or_default()
                .push(item.clone());
        }
    }
    Some(by_name)
}

#[derive(Default)]
struct ResolvingSeqs {
    applied: HashMap<String, u64>,
    cleaned: HashMap<String, u64>,
    stopped: HashMap<String, u64>,
    terminal: HashMap<String, u64>,
    premerge_ready: HashMap<String, u64>,
    review_pass: HashMap<String, u64>,
    replied: HashMap<String, u64>,
}

impl ResolvingSeqs {
    fn bump(map: &mut HashMap<String, u64>, key: &str, seq: u64) {
        if key.is_empty() {
            return;
        }
        let e = map.entry(key.to_string()).or_insert(0);
        if seq > *e {
            *e = seq;
        }
    }
}

fn inspect_run_resolution(
    rid: &str,
    seq: u64,
    run_obj: Option<&Value>,
    replied_parents: &HashSet<String>,
    resolving: &ResolvingSeqs,
    cache: &Path,
) -> (bool, bool, bool, bool) {
    let mut is_applied = resolving.applied.get(rid).copied().unwrap_or(0) > seq
        || run_obj.is_some_and(|o| b(o, "applied") || !s(o, "appliedAt").trim().is_empty());
    let mut is_cleaned = resolving.cleaned.get(rid).copied().unwrap_or(0) > seq
        || run_obj.is_some_and(|o| b(o, "cleaned"));
    let mut is_replied = replied_parents.contains(rid)
        || resolving.replied.get(rid).copied().unwrap_or(0) > seq
        || run_obj.is_some_and(|o| {
            !s(o, "repliedAt").trim().is_empty()
                || !s(o, "scoutAdoptedBy").trim().is_empty()
                || b(o, "scoutAdopted")
        });
    let mut has_result_read = run_obj.is_some_and(|o| !s(o, "resultReadAt").trim().is_empty());

    let Some(obj) = run_obj else {
        if !is_cleaned && cache.join("archive").join(rid).join("record").is_dir() {
            is_cleaned = true;
        }
        return (is_applied, is_cleaned, is_replied, has_result_read);
    };

    let rdir_str = s(obj, "dir");
    if !rdir_str.is_empty() && !(is_applied && is_replied && has_result_read) {
        let rdir = Path::new(rdir_str);
        if !is_applied
            && (crate::runs::is_applied_marker(rdir)
                || (rdir.join(".applied-cleaned").exists()
                    && !rdir.join(".generate-pending").exists()))
        {
            is_applied = true;
        }
        if !(is_applied && is_replied && has_result_read) {
            let meta = json(rdir.join("meta.json"));
            if meta.is_object() {
                if !s(&meta, "resultReadAt").trim().is_empty() {
                    has_result_read = true;
                }
                if !s(&meta, "appliedAt").trim().is_empty()
                    && !rdir.join(".generate-pending").exists()
                {
                    is_applied = true;
                }
                if !s(&meta, "repliedAt").trim().is_empty() {
                    is_replied = true;
                }
            }
        }
    }
    (is_applied, is_cleaned, is_replied, has_result_read)
}

#[allow(clippy::too_many_arguments)]
fn is_alert_event_stale(
    ev: &Value,
    seq: u64,
    now: i64,
    work_by_id: &HashMap<String, &WorkItem>,
    work_overlays: &work::ActiveRunOverlays,
    all_runs_by_id: &HashMap<String, Value>,
    replied_parents: &HashSet<String>,
    resolving: &ResolvingSeqs,
    queue_items_by_name: Option<&HashMap<String, Vec<Value>>>,
    cache: &Path,
    verbatim_head_cache: &mut HashMap<String, bool>,
) -> bool {
    let kind = s(ev, "kind");
    let pl = &ev["payload"];

    if matches!(kind, "work_ready" | "work_defer_expired" | "work_stale") {
        let wid = s(pl, "workId").trim();
        let Some(w) = (!wid.is_empty()).then(|| work_by_id.get(wid)).flatten() else {
            return false;
        };
        if w.active_claim(now).is_some() {
            return true;
        }
        if kind == "work_ready" {
            return w.state != "ready" || w.applied;
        }
        if w.state == "done" {
            return true;
        }
        if w.state == "deferred" && iso_epoch(w.defer_until.trim()).is_some_and(|ts| ts > now) {
            return true;
        }
        if kind == "work_defer_expired" {
            return w.state == "active";
        }
        if kind == "work_stale" {
            let ev_state = s(pl, "state").trim();
            if !ev_state.is_empty() && w.state != ev_state {
                return true;
            }
            return false;
        }
    }

    if kind == "queue_paused" {
        let qname = {
            let q = s(pl, "queueName").trim();
            if !q.is_empty() {
                q
            } else {
                s(pl, "name").trim()
            }
        };
        if !qname.is_empty() {
            if let Some(entries) = queue_items_by_name.and_then(|m| m.get(qname)) {
                if !entries.is_empty() && !entries.iter().any(|e| s(e, "status") == "paused") {
                    return true;
                }
            }
        }
        return false;
    }

    let rid = s(ev, "run").trim();
    if rid.is_empty() {
        return false;
    }
    let run_obj = all_runs_by_id.get(rid);
    let wid_for_run = run_obj.map(|o| s(o, "workId").trim()).unwrap_or("");
    if work_overlays.claim_for(rid, wid_for_run).is_some()
        || work_overlays.defer_for(rid, wid_for_run).is_some()
    {
        return true;
    }
    let (is_applied, is_cleaned, is_replied, has_result_read) =
        inspect_run_resolution(rid, seq, run_obj, replied_parents, resolving, cache);
    if is_applied
        || is_cleaned
        || is_replied
        || run_obj.is_some_and(|ro| !s(ro, "workClosedAt").trim().is_empty())
    {
        return true;
    }
    if let Some(ro) = run_obj {
        if s(ro, "mode") == "write"
            && matches!(s(ro, "state"), "delivered" | "rejected")
            && is_run_verbatim_in_source_head(ro, None, verbatim_head_cache)
        {
            return true;
        }
    }
    if has_result_read
        && (matches!(kind, "delivered" | "question" | "rejected" | "failed")
            || (kind == "needs_attention" && b(pl, "policyRefused")))
    {
        return true;
    }
    if kind == "stall_warning" {
        if resolving.stopped.get(rid).copied().unwrap_or(0) > seq
            || resolving.terminal.get(rid).copied().unwrap_or(0) > seq
        {
            return true;
        }
        if let Some(ro) = run_obj {
            let rst = s(ro, "state");
            if !rst.is_empty() && !matches!(rst, "running" | "starting" | "waiting" | "queued" | "scouting") {
                return true;
            }
        }
        return false;
    }
    if matches!(kind, "premerge_conflict" | "premerge_failed") {
        if resolving.premerge_ready.get(rid).copied().unwrap_or(0) > seq {
            return true;
        }
        if let Some(ro) = run_obj {
            if s(&ro["premerge"], "status") == "ready" {
                return true;
            }
        }
        return false;
    }
    if kind == "needs_attention"
        || (kind == "review_verdict" && s(pl, "verdict") == "NEEDS_CONTROLLER")
    {
        if resolving.review_pass.get(rid).copied().unwrap_or(0) > seq {
            return true;
        }
        if let Some(ro) = run_obj {
            if b(&ro["sign"], "valid") {
                return true;
            }
        }
        return false;
    }
    false
}

fn read_capacity_limits(current_repo: Option<&Path>) -> (usize, usize) {
    let user_cfg = json(config_dir().join("config.json"));
    let repo_cfg = current_repo
        .map(|r| json(r.join(".delegate.json")))
        .unwrap_or(Value::Null);
    let resolve = |env_key: &str, cfg_key: &str, default: usize| -> usize {
        if let Some(v) = parse_nonneg_usize_env(env_key) {
            return v;
        }
        for cfg in [&repo_cfg, &user_cfg] {
            if let Some(v) = cfg[cfg_key].as_u64() {
                return v as usize;
            }
        }
        default
    };
    (
        resolve("DELEGATE_MAX_ACTIVE", "maxActive", DEFAULT_MAX_ACTIVE),
        resolve(
            "DELEGATE_REPO_MAX_ACTIVE",
            "repoMaxActive",
            DEFAULT_REPO_MAX_ACTIVE,
        ),
    )
}

fn has_idle_slot(
    state: &Path,
    current_repo: Option<&Path>,
    repo_items: &[(DiscoveredRepo, Vec<Value>)],
    now: i64,
) -> bool {
    let (max_active, repo_max_active) = read_capacity_limits(current_repo);
    let mut cur_active = HashSet::new();
    let mut cur_queued = HashSet::new();
    let mut total_active = HashSet::new();

    for (repo, items) in repo_items {
        for obj in items {
            let rid = s(obj, "run").trim();
            if rid.is_empty() {
                continue;
            }
            let st = s(obj, "state");
            if matches!(st, "running" | "starting" | "waiting" | "queued" | "scouting") {
                total_active.insert(rid.to_string());
                if repo.is_current {
                    cur_active.insert(rid.to_string());
                    if matches!(st, "waiting" | "queued") {
                        cur_queued.insert(rid.to_string());
                    }
                }
            }
        }
    }
    if let Ok(rd) = fs::read_dir(state) {
        for ent in rd.flatten() {
            let p = ent.path();
            if p.extension().and_then(|e| e.to_str()) != Some("slot") {
                continue;
            }
            let rdir = PathBuf::from(read(&p).trim());
            if !rdir.is_dir() || rdir.join("exit_code").is_file() {
                continue;
            }
            if let Some(snap) = read_run_snapshot(&rdir, now) {
                let rid = s(&snap, "run").trim();
                let st = s(&snap, "state");
                if !rid.is_empty() && matches!(st, "running" | "starting" | "waiting" | "queued" | "scouting") {
                    total_active.insert(rid.to_string());
                }
            }
        }
    }

    if !cur_queued.is_empty() {
        return false;
    }
    if repo_max_active > 0 && cur_active.len() >= repo_max_active {
        return false;
    }
    if max_active > 0 && total_active.len() >= max_active {
        return false;
    }
    true
}

fn load_work_remind(state: &Path) -> BTreeMap<String, BTreeMap<String, i64>> {
    let doc = json(state.join("work-remind.json"));
    let mut out: BTreeMap<String, BTreeMap<String, i64>> = BTreeMap::new();
    let Some(map) = doc.as_object() else {
        return out;
    };
    for (k, v) in map {
        let wid = k.trim();
        if wid.is_empty() {
            continue;
        }
        if let Some(inner) = v.as_object() {
            let mut per_caller = BTreeMap::new();
            for (ck, cv) in inner {
                let c = ck.trim();
                if c.is_empty() {
                    continue;
                }
                if let Some(ts) = parse_remind_ts(cv) {
                    per_caller.insert(c.to_string(), ts);
                }
            }
            if !per_caller.is_empty() {
                out.insert(wid.to_string(), per_caller);
            }
        } else if let Some(ts) = parse_remind_ts(v) {
            let mut per_caller = BTreeMap::new();
            per_caller.insert("default".to_string(), ts);
            out.insert(wid.to_string(), per_caller);
        }
    }
    out
}

fn parse_remind_ts(v: &Value) -> Option<i64> {
    if let Some(n) = v.as_i64() {
        return Some(n);
    }
    if let Some(f) = v.as_f64() {
        return Some(f as i64);
    }
    v.as_str().and_then(iso_epoch)
}

fn save_work_remind(state: &Path, remind_map: &BTreeMap<String, BTreeMap<String, i64>>, now: i64) {
    let _ = fs::create_dir_all(state);
    let cutoff = now - 7 * 86_400;
    let mut root = serde_json::Map::new();
    for (wid, per_caller) in remind_map {
        let mut inner = serde_json::Map::new();
        for (ck, &ts) in per_caller {
            if ts >= cutoff {
                inner.insert(
                    ck.clone(),
                    json!(format_epoch(ts, false, "%Y-%m-%dT%H:%M:%SZ")),
                );
            }
        }
        if !inner.is_empty() {
            root.insert(wid.clone(), Value::Object(inner));
        }
    }
    let _ = write_json(state.join("work-remind.json"), &Value::Object(root));
}

fn load_auth_remind(state: &Path) -> BTreeMap<String, BTreeMap<String, i64>> {
    let doc = json(state.join("auth-remind.json"));
    let mut out: BTreeMap<String, BTreeMap<String, i64>> = BTreeMap::new();
    let Some(map) = doc.as_object() else {
        return out;
    };
    for (k, v) in map {
        let key = k.trim();
        if key.is_empty() {
            continue;
        }
        if let Some(inner) = v.as_object() {
            let mut per_caller = BTreeMap::new();
            for (ck, cv) in inner {
                let c = ck.trim();
                if c.is_empty() {
                    continue;
                }
                if let Some(ts) = parse_remind_ts(cv) {
                    per_caller.insert(c.to_string(), ts);
                }
            }
            if !per_caller.is_empty() {
                out.insert(key.to_string(), per_caller);
            }
        }
    }
    out
}

fn save_auth_remind(state: &Path, remind_map: &BTreeMap<String, BTreeMap<String, i64>>, now: i64) {
    let _ = fs::create_dir_all(state);
    let cutoff = now - 30 * 86_400;
    let mut root = serde_json::Map::new();
    for (key, per_caller) in remind_map {
        let mut inner = serde_json::Map::new();
        for (ck, &ts) in per_caller {
            if ts >= cutoff {
                inner.insert(
                    ck.clone(),
                    json!(format_epoch(ts, false, "%Y-%m-%dT%H:%M:%SZ")),
                );
            }
        }
        if !inner.is_empty() {
            root.insert(key.clone(), Value::Object(inner));
        }
    }
    let _ = write_json(state.join("auth-remind.json"), &Value::Object(root));
}

fn reconcile_auth_remind(state: &Path, active_keys: &BTreeSet<String>, now: i64) {
    let path = state.join("auth-remind.json");
    if !path.is_file() {
        return;
    }
    let mut remind_map = load_auth_remind(state);
    let before = remind_map.len();
    remind_map.retain(|k, _| active_keys.contains(k));
    if remind_map.len() != before {
        save_auth_remind(state, &remind_map, now);
    }
}

fn append_stop_log(state: &Path, rec: Value, now: i64) {
    let _ = fs::create_dir_all(state);
    let path = state.join("stop-hook.jsonl");
    let mut row = rec.as_object().cloned().unwrap_or_default();
    row.insert(
        "ts".to_string(),
        json!(format_epoch(now, false, "%Y-%m-%dT%H:%M:%SZ")),
    );
    let line = format!("{}\n", Value::Object(row));
    if let Ok(mut fh) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = fh.write_all(line.as_bytes());
    }
}

fn run_label(obj: &Value, repo_label: &str, is_current: bool) -> String {
    let raw = {
        let c = s(obj, "chainName");
        if !c.is_empty() {
            c
        } else {
            let n = s(obj, "name");
            if !n.is_empty() {
                n
            } else {
                let r = s(obj, "run");
                if !r.is_empty() {
                    r
                } else {
                    "?"
                }
            }
        }
    };
    let clean = raw.replace(['\n', '\r'], " ");
    if is_current {
        clean
    } else {
        format!("【{repo_label}】{clean}")
    }
}

fn build_chain_ids_for_run(
    rid: &str,
    obj: &Value,
    parent_map: &HashMap<String, String>,
    repo_root: Option<&Path>,
    state: &Path,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    if !rid.is_empty() && seen.insert(rid.to_string()) {
        out.push(rid.to_string());
    }
    let mut cur = s(obj, "parent").trim().to_string();
    for _ in 0..64 {
        if cur.is_empty() || !seen.insert(cur.clone()) {
            break;
        }
        out.push(cur.clone());
        if let Some(next) = parent_map.get(&cur) {
            cur = next.clone();
        } else {
            let repo_str = repo_root.map(|p| p.to_string_lossy().into_owned());
            let tail = work::run_chain_ids_for_ref(&cur, repo_str.as_deref(), state);
            for t in tail.into_iter().skip(1) {
                if seen.insert(t.clone()) {
                    out.push(t);
                }
            }
            break;
        }
    }
    out
}

fn format_downstream_preview(ids: &[String]) -> String {
    if ids.len() <= 3 {
        ids.join("、")
    } else {
        format!("{} 等", ids[..3].join("、"))
    }
}

fn build_unmerged_reason(
    obj: &Value,
    expired_deferred: bool,
    blocked_downstream: &[String],
    wait_mins: u64,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    let pm = &obj["premerge"];
    if pm.is_object() {
        match s(pm, "status") {
            "failed" => {
                let layer = s(pm, "failedLayer").trim();
                if !layer.is_empty() {
                    parts.push(format!("预合并失败：{layer}"));
                } else {
                    parts.push("预合并失败".to_string());
                }
            }
            "conflict" => {
                let conflicts = strings(&pm["conflicts"]);
                if let Some(first) = conflicts.first() {
                    if conflicts.len() > 1 {
                        parts.push(format!("预合并冲突：{first} 等 {} 个文件", conflicts.len()));
                    } else {
                        parts.push(format!("预合并冲突：{first}"));
                    }
                } else {
                    parts.push("预合并冲突".to_string());
                }
            }
            _ => {}
        }
    }
    if s(&obj["review"], "verdict") == "NEEDS_CONTROLLER" && !b(&obj["sign"], "valid") {
        parts.push("需主控审查签字".to_string());
    }
    if expired_deferred {
        parts.push("暂缓已到期".to_string());
    }
    if s(obj, "state") == "rejected" {
        parts.push("验收未通过".to_string());
    }
    if !blocked_downstream.is_empty() {
        let preview = format_downstream_preview(blocked_downstream);
        parts.push(format!(
            "挡 {} 个下游（{preview}），已等 {wait_mins} 分钟",
            blocked_downstream.len()
        ));
    }
    parts.join("；")
}

fn repo_prefix_cmd(repo_root: Option<&Path>, is_current: bool, cmd: &str) -> String {
    if is_current {
        cmd.to_string()
    } else if let Some(rr) = repo_root {
        format!("cd {} && {cmd}", shell_quote(&rr.to_string_lossy()))
    } else {
        cmd.to_string()
    }
}

#[derive(Clone, Debug)]
enum TemplateKind {
    UnreadDelivery {
        name: String,
        run: String,
    },
    Question {
        name: String,
        run: String,
    },
    Waiter {
        name: String,
        count: usize,
        any_current: bool,
        run_ids: Vec<String>,
        fastest_eta: Option<String>,
    },
    Unmerged {
        name: String,
        run: String,
        reason: String,
    },
    WorkReady {
        wid: String,
        title: String,
        hours: u64,
        brief: String,
    },
    WorkMissingBrief {
        wid: String,
        title: String,
    },
    WorkVerify {
        wid: String,
        title: String,
        wait_secs: i64,
        blocked_downstream: Vec<String>,
        applied: bool,
    },
    WorkApplyConflict {
        wid: String,
        title: String,
        run: Option<String>,
        files: Vec<String>,
    },
    UnreadEvent {
        preview: String,
        cursor_seq: u64,
    },
    Adopt {
        name: String,
        run: String,
    },
    OwnerDrop {
        repo_prefix: String,
        primary_path: String,
        count: usize,
        size_text: String,
        time_text: String,
        matched_qid: Option<String>,
        matched_title: Option<String>,
        sole_open_act_id: Option<String>,
    },
    ColabIdle {
        gpu: String,
        idle_mins: u64,
        rate: String,
        session: Option<String>,
        reason: String,
    },
    AuthFailed {
        provider: String,
        account: String,
        login_cmd: String,
        reason: String,
        auth_failed_epoch: i64,
        dedup_key: String,
    },
    TableAlert {
        table_id: String,
        table_title: String,
        alert_id: String,
        severity: String,
        message: String,
        next: String,
        work_id: Option<String>,
        detail_path: Option<String>,
        repo_prefix: String,
        cooldown_key: String,
    },
}

fn quote_path_if_needed(p: &str) -> String {
    if !p.is_empty()
        && p.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.'))
    {
        p.to_string()
    } else {
        shell_quote(p)
    }
}

#[derive(Clone, Debug)]
pub struct PendingItem {
    priority_tier: u8,
    stall_score: u64,
    blocked_downstream: Vec<String>,
    wait_secs: i64,
    is_orphan: bool,
    hook_kind: &'static str,
    category: &'static str,
    category_label: &'static str,
    target_id: String,
    display_name: String,
    repo_root: Option<PathBuf>,
    is_current: bool,
    status_text: String,
    work_id_for_cooldown: Option<String>,
    template: TemplateKind,
}

impl PendingItem {
    fn next_command(&self, format: HookFormat) -> String {
        match &self.template {
            TemplateKind::UnreadDelivery { run, .. } => {
                let cmd = repo_prefix_cmd(
                    self.repo_root.as_deref(),
                    self.is_current,
                    &format!("delegate card {run}"),
                );
                format!("`{cmd}`")
            }
            TemplateKind::Question { run, .. } => {
                let c1 = repo_prefix_cmd(
                    self.repo_root.as_deref(),
                    self.is_current,
                    &format!("delegate result {run}"),
                );
                let c2 = repo_prefix_cmd(
                    self.repo_root.as_deref(),
                    self.is_current,
                    &format!("delegate reply {run} \"<决定>\""),
                );
                format!("`{c1}`，再 `{c2}`")
            }
            TemplateKind::Waiter { any_current, .. } => {
                let wcmd = if *any_current {
                    "delegate wait --any"
                } else {
                    "delegate wait --machine"
                };
                crate::hosts::waiter_next_command_hint(format, wcmd)
            }
            TemplateKind::Unmerged { run, .. } => {
                let card_cmd = repo_prefix_cmd(
                    self.repo_root.as_deref(),
                    self.is_current,
                    &format!("delegate card {run}"),
                );
                format!(
                    "`{card_cmd}`；合不了用 `delegate work defer {run} --until 4h --reason \"…\"`"
                )
            }
            TemplateKind::WorkReady { wid, brief, .. } => {
                let start_cmd = repo_prefix_cmd(
                    self.repo_root.as_deref(),
                    self.is_current,
                    &format!("delegate start --work {wid} --prompt-file {brief}"),
                );
                format!("`{start_cmd}`")
            }
            TemplateKind::WorkMissingBrief { wid, .. } => {
                format!(
                    "`delegate work wait {wid} --brief <文件>`（无需派活则 `delegate work close {wid} --evidence \"…\"`）"
                )
            }
            TemplateKind::WorkVerify { wid, .. } => {
                format!("`delegate work close {wid} --evidence \"…\"`")
            }
            TemplateKind::WorkApplyConflict { wid, run, .. } => {
                let close_cmd = format!("delegate work close {wid} --evidence \"…\"");
                if let Some(r) = run.as_deref().filter(|s| !s.is_empty()) {
                    let reply_cmd = repo_prefix_cmd(
                        self.repo_root.as_deref(),
                        self.is_current,
                        &format!("delegate reply {r} --sync=agent \"…\""),
                    );
                    format!("解冲突后 `{close_cmd}`，或撤销后 `{reply_cmd}`")
                } else {
                    format!("解冲突后 `{close_cmd}`")
                }
            }
            TemplateKind::UnreadEvent { cursor_seq, .. } => {
                format!("`delegate events --since {cursor_seq}`")
            }
            TemplateKind::Adopt { run, .. } => {
                format!("`delegate adopt {run}`")
            }
            TemplateKind::OwnerDrop {
                primary_path,
                count,
                matched_qid,
                ..
            } => {
                let ack_arg = if *count > 1 {
                    "--all".to_string()
                } else {
                    quote_path_if_needed(primary_path)
                };
                let repo_flag = if !self.is_current {
                    self.repo_root
                        .as_deref()
                        .map(|r| format!(" --repo {}", shell_quote(&r.to_string_lossy())))
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                let ack_cmd = format!("delegate work ack-drop {ack_arg}{repo_flag}");
                if let Some(qid) = matched_qid {
                    format!("核实后 `delegate work close {qid} --evidence \"…\"`；若无关则 `{ack_cmd}`")
                } else {
                    format!("处理后 `{ack_cmd}`")
                }
            }
            TemplateKind::ColabIdle { session, .. } => {
                crate::colab::colab_stop_command(session.as_deref())
            }
            TemplateKind::AuthFailed { login_cmd, .. } => format!("`{login_cmd}`"),
            TemplateKind::TableAlert { next, .. } => {
                let cmd = repo_prefix_cmd(self.repo_root.as_deref(), self.is_current, next);
                format!("`{cmd}`")
            }
        }
    }

    pub fn format_block_reason(&self, remaining: usize, format: HookFormat) -> String {
        let more = if remaining > 0 {
            format!("（另有 {remaining} 件：`delegate hook pending`）")
        } else {
            String::new()
        };
        let next = self.next_command(format);
        match &self.template {
            TemplateKind::UnreadDelivery { name, .. } => {
                format!("{name} 已交付待看。下一步：{next}{more}")
            }
            TemplateKind::Question { name, .. } => {
                format!("{name} 在等你决定。下一步：{next}{more}")
            }
            TemplateKind::Waiter {
                name,
                count,
                fastest_eta,
                ..
            } => {
                let tail = match (
                    fastest_eta.as_deref().filter(|s| !s.is_empty()),
                    remaining > 0,
                ) {
                    (Some(eta), true) => {
                        format!("（最快预计 {eta}；另有 {remaining} 件：`delegate hook pending`）")
                    }
                    (Some(eta), false) => format!("（最快预计 {eta}）"),
                    (None, true) => more,
                    (None, false) => String::new(),
                };
                format!("{name} 等 {count} 个委派在跑，没有挂等待。下一步：{next}{tail}")
            }
            TemplateKind::Unmerged { name, reason, .. } => {
                let paren = if reason.is_empty() {
                    String::new()
                } else {
                    format!("（{reason}）")
                };
                format!("{name} 已交付未合入{paren}。下一步：{next}{more}")
            }
            TemplateKind::WorkReady {
                wid, title, hours, ..
            } => {
                let t = clip_title(title, TITLE_MAX_CHARS);
                format!("[{wid}] {t} 就绪 {hours} 小时没派。下一步：{next}{more}")
            }
            TemplateKind::WorkMissingBrief { wid, title } => {
                let t = clip_title(title, TITLE_MAX_CHARS);
                format!("[{wid}] {t} 没有任务说明。下一步：{next}{more}")
            }
            TemplateKind::WorkVerify {
                wid,
                title,
                wait_secs,
                blocked_downstream,
                applied,
            } => {
                let t = clip_title(title, TITLE_MAX_CHARS);
                let label = if *applied { "已合入待结项" } else { "待闭环" };
                if blocked_downstream.is_empty() {
                    let h = (*wait_secs).max(0) / 3600;
                    if *applied && h == 0 {
                        format!("[{wid}] {t} {label}。下一步：{next}{more}")
                    } else {
                        format!("[{wid}] {t} {label} {h} 小时。下一步：{next}{more}")
                    }
                } else {
                    let preview = format_downstream_preview(blocked_downstream);
                    let dur = if *wait_secs < 3600 {
                        format!("{} 分钟", (*wait_secs).max(0) / 60)
                    } else {
                        format!("{} 小时", (*wait_secs).max(0) / 3600)
                    };
                    format!(
                        "[{wid}] {t} {label} {dur}（挡 {} 个下游：{preview}）。下一步：{next}{more}",
                        blocked_downstream.len()
                    )
                }
            }
            TemplateKind::WorkApplyConflict {
                wid, title, files, ..
            } => {
                let t = clip_title(title, TITLE_MAX_CHARS);
                let files_tag = if files.is_empty() {
                    String::new()
                } else {
                    let shown: Vec<&str> = files.iter().take(3).map(String::as_str).collect();
                    if files.len() > 3 {
                        format!("（{} 等 {} 个文件）", shown.join("、"), files.len())
                    } else {
                        format!("（{}）", shown.join("、"))
                    }
                };
                format!("[{wid}] {t} 合入中（有冲突）{files_tag}。下一步：{next}{more}")
            }
            TemplateKind::UnreadEvent { preview, .. } => {
                format!("{preview}。下一步：{next}{more}")
            }
            TemplateKind::Adopt { name, .. } => {
                format!("{name} 属同终端/同工作目录已失效会话。下一步：{next}{more}")
            }
            TemplateKind::OwnerDrop {
                repo_prefix,
                primary_path,
                count,
                size_text,
                time_text,
                matched_qid,
                matched_title,
                sole_open_act_id,
            } => {
                let path_disp = if *count > 1 {
                    format!("{primary_path} 等 {count} 个文件")
                } else {
                    primary_path.clone()
                };
                let detail = if let Some(qid) = matched_qid {
                    let t = matched_title
                        .as_deref()
                        .map(|s| format!(" {}", clip_title(s, TITLE_MAX_CHARS)))
                        .unwrap_or_default();
                    format!("{size_text}，{time_text}，可能对应 [{qid}]{t}")
                } else if let Some(sid) = sole_open_act_id {
                    format!("{size_text}，{time_text}，本仓待动手项：{sid}")
                } else {
                    format!("{size_text}，{time_text}")
                };
                format!("{repo_prefix}交接目录新文件 {path_disp}（{detail}）。下一步：{next}{more}")
            }
            TemplateKind::ColabIdle {
                gpu,
                idle_mins,
                rate,
                reason,
                ..
            } => {
                let detail = if reason.is_empty() {
                    String::new()
                } else {
                    format!("（{reason}）")
                };
                format!(
                    "[Colab 空转] {gpu} 空转 {idle_mins}m ({rate} CU/h){detail} · 下一步：{next}{more}"
                )
            }
            TemplateKind::AuthFailed {
                provider,
                account,
                reason,
                ..
            } => {
                let detail = if reason.is_empty() || reason == "登录已失效" {
                    String::new()
                } else {
                    format!("（{reason}）")
                };
                format!(
                    "[账号登录失效] {provider} 账号 {account} 登录已失效{detail}。下一步：{next}{more}"
                )
            }
            TemplateKind::TableAlert {
                table_id,
                table_title,
                alert_id,
                message,
                detail_path,
                repo_prefix,
                ..
            } => {
                let dp = detail_path
                    .as_deref()
                    .filter(|p| !p.is_empty())
                    .map(|p| format!("（原文：{p}）"))
                    .unwrap_or_default();
                format!(
                    "{repo_prefix}[{table_title}] {message}{dp}。下一步：{next}；暂缓：`delegate table snooze {table_id}:{alert_id} --until 4h --reason \"…\"`{more}"
                )
            }
        }
    }

    fn format_pending_line(&self) -> String {
        if let TemplateKind::ColabIdle {
            gpu,
            idle_mins,
            rate,
            session,
            ..
        } = &self.template
        {
            let stop_cmd = crate::colab::colab_stop_command(session.as_deref());
            return format!(
                "[Colab 空转] {gpu} 空转 {idle_mins}m ({rate} CU/h) · 下一步：{stop_cmd}"
            );
        }
        let next = self.next_command(HookFormat::Claude);
        let obj = match &self.template {
            TemplateKind::WorkReady { wid, title, .. }
            | TemplateKind::WorkMissingBrief { wid, title }
            | TemplateKind::WorkVerify { wid, title, .. }
            | TemplateKind::WorkApplyConflict { wid, title, .. } => {
                format!("[{wid}] {}", clip_title(title, TITLE_MAX_CHARS))
            }
            _ => self.display_name.clone(),
        };
        format!(
            "[{}] {obj} · {} · 下一步：{next}",
            self.category_label, self.status_text
        )
    }

    fn to_json(&self, format: HookFormat) -> Value {
        let mut obj = json!({
            "category": self.category,
            "categoryLabel": self.category_label,
            "hook": self.hook_kind,
            "priority": self.priority_tier,
            "stallScore": self.stall_score,
            "blockedDownstream": self.blocked_downstream,
            "target": self.target_id,
            "name": self.display_name,
            "repo": self.repo_root.as_ref().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
            "isCurrent": self.is_current,
            "status": self.status_text,
            "next": self.next_command(format),
            "message": self.format_block_reason(0, format),
        });
        if let TemplateKind::Waiter {
            fastest_eta: Some(eta),
            ..
        } = &self.template
        {
            obj["fastestEta"] = json!(eta);
        }
        if let TemplateKind::ColabIdle {
            gpu,
            idle_mins,
            rate,
            session,
            ..
        } = &self.template
        {
            obj["gpu"] = json!(gpu);
            obj["idleMins"] = json!(idle_mins);
            obj["rate"] = json!(rate);
            if let Some(sess) = session {
                obj["session"] = json!(sess);
            }
        }
        if let TemplateKind::AuthFailed {
            provider,
            account,
            login_cmd,
            auth_failed_epoch,
            dedup_key,
            ..
        } = &self.template
        {
            obj["provider"] = json!(provider);
            obj["account"] = json!(account);
            obj["loginCommand"] = json!(login_cmd);
            obj["authFailedEpoch"] = json!(auth_failed_epoch);
            obj["dedupKey"] = json!(dedup_key);
        }
        if let TemplateKind::TableAlert {
            table_id,
            table_title,
            alert_id,
            severity,
            work_id,
            detail_path,
            ..
        } = &self.template
        {
            obj["tableId"] = json!(table_id);
            obj["tableTitle"] = json!(table_title);
            obj["alertId"] = json!(alert_id);
            obj["severity"] = json!(severity);
            if let Some(wid) = work_id {
                obj["workId"] = json!(wid);
            }
            if let Some(dp) = detail_path {
                obj["detailPath"] = json!(dp);
            }
        }
        obj
    }

    fn stop_log_record(&self, format: HookFormat) -> Value {
        let fmt_str = format.as_str();
        match &self.template {
            TemplateKind::Waiter { run_ids, .. } => json!({
                "hook": self.hook_kind,
                "runs": self.display_name,
                "runIds": run_ids,
                "format": fmt_str,
            }),
            TemplateKind::WorkReady { wid, .. }
            | TemplateKind::WorkMissingBrief { wid, .. }
            | TemplateKind::WorkVerify { wid, .. }
            | TemplateKind::WorkApplyConflict { wid, .. } => json!({
                "hook": self.hook_kind,
                "runs": wid,
                "workIds": [wid],
                "format": fmt_str,
            }),
            TemplateKind::TableAlert {
                table_id,
                alert_id,
                work_id,
                ..
            } => {
                let token = crate::tables::hook_token(table_id, alert_id);
                let mut rec = json!({
                    "hook": self.hook_kind,
                    "runs": token,
                    "runIds": [token],
                    "tableId": table_id,
                    "alertId": alert_id,
                    "format": fmt_str,
                });
                if let Some(wid) = work_id.as_deref().filter(|s| !s.is_empty()) {
                    rec["workIds"] = json!([wid]);
                }
                rec
            }
            _ => json!({
                "hook": self.hook_kind,
                "runs": self.display_name,
                "runIds": if self.target_id.is_empty() { Vec::<String>::new() } else { vec![self.target_id.clone()] },
                "format": fmt_str,
            }),
        }
    }
}

/// Strictly zero-lock, zero-disk-write, zero-git fastest delivery clock for uncovered
/// live runs in the existing `waiter` reminder (never adds new blocking conditions).
fn fastest_waiter_eta(
    state: &Path,
    now: i64,
    uncovered: &[(String, String, bool, Option<PathBuf>, Value)],
) -> Option<String> {
    if uncovered.is_empty() {
        return None;
    }
    let model = crate::speed::load_or_refresh_eta_model_in(state, now, false);
    let mut visible: Vec<PathBuf> = Vec::new();
    let mut precomputed: HashMap<PathBuf, Value> = HashMap::new();
    for (_, _, _, rdir, obj) in uncovered {
        if let Some(p) = rdir {
            visible.push(p.clone());
            precomputed.insert(p.clone(), obj.clone());
        }
    }
    let ctx = crate::eta::LiveContext::capture_readonly(state, now, &visible, precomputed, None);
    let mut best: Option<(i64, String)> = None;
    for (_, _, _, rdir, obj) in uncovered {
        let re = if let Some(p) = rdir.as_deref().filter(|p| p.join("meta.json").is_file()) {
            crate::eta::estimate_run_with_status(p, obj, &model, &ctx)
        } else if let Some(fb) = crate::eta::estimate_live_status_fallback(obj, &model, now) {
            fb
        } else {
            continue;
        };
        if re.blocker.is_some() {
            continue;
        }
        let Some(del) = re.to_delivered else {
            continue;
        };
        let verb = if re.mode == "write" { "交付" } else { "答复" };
        let text = if del.p50_sec < 300.0 {
            format!("<5m {verb}")
        } else {
            format!("{} {verb}", crate::eta::format_clock(del.rounded_p50_at, now))
        };
        if best.as_ref().is_none_or(|(ts, _)| del.rounded_p50_at < *ts) {
            best = Some((del.rounded_p50_at, text));
        }
    }
    best.map(|(_, text)| text)
}

struct ClaimedDisplay {
    target: String,
    title: String,
    label: String,
    note: String,
    at: String,
    until: String,
}

impl ClaimedDisplay {
    fn to_json(&self) -> Value {
        json!({
            "target": self.target,
            "title": self.title,
            "label": self.label,
            "note": self.note,
            "at": self.at,
            "until": self.until,
        })
    }
}

struct EvalOutput {
    items: Vec<PendingItem>,
    claimed_items: Vec<ClaimedDisplay>,
    pending_runs: Vec<String>,
    controller_pending_runs: Vec<String>,
    stale_pending_runs: Vec<String>,
    caller_id: String,
    allow_cross_session: bool,
    table_warnings: Vec<Value>,
    fresh_table_keys: BTreeSet<String>,
    active_table_alert_keys: BTreeSet<String>,
    active_auth_fail_keys: BTreeSet<String>,
}

/// Whether `caller_id` has actually used delegate in the current repo (recorded in
/// `sessions.json` for this repo, or owns a run/work item in this repo). Sessions
/// that have never used delegate in this repo never receive cross-session penetration,
/// orphan takeover, adoptable, or ownerless reminders.
fn session_used_delegate_in_repo(
    caller_id: &str,
    sessions: &serde_json::Map<String, Value>,
    current_repo_str: &str,
    cur_cwd: &str,
    repo_items: &[(DiscoveredRepo, Vec<Value>)],
    work_items: &[WorkItem],
) -> bool {
    if caller_id.is_empty() {
        return true;
    }
    if let Some(rec) = sessions.get(caller_id) {
        let rec_repos = strings(&rec["repos"]);
        if !rec_repos.is_empty() {
            if current_repo_str.is_empty() && cur_cwd.is_empty() {
                return true;
            }
            let matched = if !current_repo_str.is_empty() {
                rec_repos
                    .iter()
                    .any(|r| norm_path_str(r) == current_repo_str)
            } else {
                rec_repos.iter().any(|r| {
                    let nr = norm_path_str(r);
                    !nr.is_empty()
                        && (nr == cur_cwd || cur_cwd.starts_with(&format!("{nr}/")))
                })
            };
            if matched {
                return true;
            }
        } else {
            let rec_cwd = norm_path_str(s(rec, "cwd"));
            if current_repo_str.is_empty() && cur_cwd.is_empty() {
                return true;
            }
            if !rec_cwd.is_empty() {
                let matched = if !current_repo_str.is_empty() {
                    rec_cwd == current_repo_str
                        || rec_cwd.starts_with(&format!("{current_repo_str}/"))
                } else {
                    rec_cwd == cur_cwd
                };
                if matched {
                    return true;
                }
            }
        }
    }
    for (repo, items) in repo_items {
        if !repo.is_current {
            continue;
        }
        if items.iter().any(|obj| {
            if get_run_caller_readonly(obj) != caller_id {
                return false;
            }
            if current_repo_str.is_empty() {
                return true;
            }
            let raw_wd = {
                let direct = s(obj, "workdir").trim();
                if !direct.is_empty() {
                    direct.to_string()
                } else {
                    let rdir = s(obj, "dir").trim();
                    if !rdir.is_empty() {
                        s(&json(Path::new(rdir).join("meta.json")), "workdir")
                            .trim()
                            .to_string()
                    } else {
                        String::new()
                    }
                }
            };
            if raw_wd.is_empty() {
                return true;
            }
            let wd_repo = git_toplevel_pure(&raw_wd)
                .map(|p| norm_path_str(&p.to_string_lossy()))
                .unwrap_or_else(|| norm_path_str(&raw_wd));
            wd_repo == current_repo_str
        }) {
            return true;
        }
    }
    if work_items.iter().any(|w| {
        w.caller.trim() == caller_id && {
            let wr = norm_path_str(&w.repo);
            current_repo_str.is_empty() || wr.is_empty() || wr == current_repo_str
        }
    }) {
        return true;
    }
    false
}

fn evaluate_core(
    state: &Path,
    cache: &Path,
    payload: &Value,
    cwd: &str,
    now: i64,
    mode: EvalMode,
) -> EvalOutput {
    let (caller_id, caller_source) = resolve_caller(payload);
    let (cur_harness, cur_tty, cur_cwd) = touch_caller_session_for(
        state,
        &caller_id,
        &caller_source,
        cwd,
        now,
        mode == EvalMode::Check,
    );
    let orphan_secs = parse_pos_f64_env(
        "DELEGATE_ORPHAN_TAKEOVER_HOURS",
        DEFAULT_ORPHAN_TAKEOVER_HOURS,
    ) * 3600.0;
    let stall_penetrate_secs = (parse_pos_f64_env(
        "DELEGATE_STALL_PENETRATE_MINUTES",
        DEFAULT_STALL_PENETRATE_MINUTES,
    ) * 60.0) as i64;
    let stall_verify_secs = (parse_pos_f64_env(
        "DELEGATE_STALL_VERIFY_MINUTES",
        DEFAULT_STALL_VERIFY_MINUTES,
    ) * 60.0) as i64;
    let verify_stale_secs = (parse_pos_f64_env(
        "DELEGATE_WORK_STALE_VERIFY_HOURS",
        DEFAULT_STALE_VERIFY_HOURS,
    ) * 3600.0) as i64;
    let ready_stale_secs =
        (parse_pos_f64_env("DELEGATE_WORK_STALE_READY_HOURS", DEFAULT_STALE_READY_HOURS) * 3600.0)
            as i64;
    let missing_brief_grace_secs = (parse_pos_f64_env(
        "DELEGATE_WORK_MISSING_BRIEF_GRACE_HOURS",
        DEFAULT_MISSING_BRIEF_GRACE_HOURS,
    ) * 3600.0) as i64;
    let cooldown_secs = (parse_pos_f64_env(
        "DELEGATE_WORK_REMIND_COOLDOWN_HOURS",
        DEFAULT_REMIND_COOLDOWN_HOURS,
    ) * 3600.0) as i64;

    let current_only = env_nonempty("DELEGATE_STOP_HOOK_CURRENT_ONLY").as_deref() == Some("1");
    let cursors_doc = json(state.join("cursors.json"));
    let mut liveness = CallerLivenessChecker::new(
        state,
        cursors_doc.clone(),
        now,
        orphan_secs,
        caller_id.clone(),
        cur_harness,
        cur_tty,
        cur_cwd,
    );

    let index_runs = load_index_runs(state);
    let work_items = work::load_readonly_in_at(state, now);
    let work_by_id: HashMap<String, &WorkItem> = work_items
        .iter()
        .filter(|w| !w.id.is_empty())
        .map(|w| (w.id.clone(), w))
        .collect();
    let repos = discover_repos(state, cache, cwd, &index_runs, current_only);

    let mut repo_items: Vec<(DiscoveredRepo, Vec<Value>)> = Vec::new();
    let mut all_runs_by_id: HashMap<String, Value> = HashMap::new();
    let mut replied_parents: HashSet<String> = HashSet::new();
    let mut parent_map: HashMap<String, String> = HashMap::new();

    for (rdir_key, entry) in &index_runs {
        if entry["status"].is_object() {
            let mut st_obj = entry["status"].clone();
            if s(&st_obj, "dir").is_empty() {
                st_obj["dir"] = json!(rdir_key);
            }
            overlay_index_meta(
                &mut st_obj,
                &entry["meta"],
                (!rdir_key.is_empty()).then(|| Path::new(rdir_key.as_str())),
            );
            let rid = s(&st_obj, "run").to_string();
            let par = s(&st_obj, "parent").to_string();
            if !rid.is_empty() {
                if !par.is_empty() {
                    parent_map.insert(rid.clone(), par.clone());
                    replied_parents.insert(par);
                }
                all_runs_by_id.insert(rid, st_obj);
            }
        }
    }

    let mut all_repo_runs_flat: Vec<Value> = Vec::new();
    for repo in repos {
        let items = fetch_status(&repo.runs_dir, &index_runs, now);
        for obj in &items {
            let rid = s(obj, "run").to_string();
            let par = s(obj, "parent").to_string();
            if !rid.is_empty() {
                if !par.is_empty() {
                    parent_map.insert(rid.clone(), par.clone());
                    replied_parents.insert(par);
                }
                all_runs_by_id.insert(rid, obj.clone());
            }
            all_repo_runs_flat.push(obj.clone());
        }
        repo_items.push((repo, items));
    }

    let pending_runs = classify_pending_runs(&all_repo_runs_flat);
    let work_items_json: Vec<Value> = work_items.iter().map(work::WorkItem::to_json).collect();
    let pending_split = crate::pulse::split_pending_runs(&all_repo_runs_flat, &work_items_json, now);

    let current_repo = git_toplevel_pure(cwd);
    let current_repo_str = current_repo
        .as_deref()
        .map(|p| norm_path_str(&p.to_string_lossy()))
        .unwrap_or_default();
    let caller_used_delegate = session_used_delegate_in_repo(
        &caller_id,
        &liveness.sessions,
        &current_repo_str,
        &liveness.cur_cwd,
        &repo_items,
        &work_items,
    );
    let allow_cross_session =
        mode == EvalMode::Pending || caller_id.is_empty() || caller_used_delegate;

    let mut out_items: Vec<PendingItem> = Vec::new();
    let mut covered_run_ids: HashSet<String> = HashSet::new();
    let mut adoptable_runs: Vec<(String, String, Option<PathBuf>, bool)> = Vec::new();
    let mut adoptable_seen: HashSet<String> = HashSet::new();

    let (work_fresh_def, work_expired_def) = work_deferred_runs(&work_items, now);
    let (work_owner_blocked_wids, work_owner_blocked_runs) = work_owner_blocked_refs(&work_items);
    let work_overlays = work::collect_active_run_overlays(&work_items, now);
    let mut claimed_items: Vec<ClaimedDisplay> = Vec::new();
    for item in &work_items {
        if item.state == "done" {
            continue;
        }
        if let Some((note, at, until)) = item.active_claim(now) {
            claimed_items.push(ClaimedDisplay {
                target: item.id.clone(),
                title: item.title.replace(['\n', '\r'], " ").trim().to_string(),
                label: work::active_claim_label(note, at, now),
                note: note.to_string(),
                at: at.to_string(),
                until: until.to_string(),
            });
        }
        for (rid, rc) in &item.run_claims {
            if rc.is_active(now) {
                claimed_items.push(ClaimedDisplay {
                    target: rid.clone(),
                    title: item.title.replace(['\n', '\r'], " ").trim().to_string(),
                    label: work::active_claim_label(&rc.note, &rc.at, now),
                    note: rc.note.clone(),
                    at: rc.at.clone(),
                    until: rc.until.clone(),
                });
            }
        }
    }
    let procs = if !repo_items.is_empty() {
        list_processes()
    } else {
        Vec::new()
    };
    let applying_procs: Vec<(Vec<String>, Option<PathBuf>)> = procs
        .iter()
        .filter_map(|(argv, pcwd)| {
            match_delegate_subcmd(argv, "apply")
                .or_else(|| match_delegate_subcmd(argv, "land"))
                .map(|a| (a, pcwd.clone()))
        })
        .collect();
    let merging_procs: Vec<(Vec<String>, Option<PathBuf>)> = procs
        .iter()
        .filter_map(|(argv, pcwd)| match_delegate_subcmd(argv, "merge").map(|a| (a, pcwd.clone())))
        .collect();
    let (gate_cwds, lane_runs) = active_lane_state(state, &procs);

    let mut live_current: Vec<(String, String, Value, Option<PathBuf>)> = Vec::new();
    let mut live_other: Vec<(String, String, Value, Option<PathBuf>)> = Vec::new();
    let mut pending_unmerged_candidates: Vec<PendingItem> = Vec::new();
    let mut pending_unread_fallback_runs: Vec<PendingItem> = Vec::new();
    let mut verbatim_head_cache: HashMap<String, bool> = HashMap::new();

    // ------------------------------------------------------------------
    // 1. Scan leaf runs across discovered repositories
    // ------------------------------------------------------------------
    for (repo, items) in &repo_items {
        if items.is_empty() {
            continue;
        }
        let mut all_by_id: HashMap<String, Value> = HashMap::new();
        let mut parents: HashSet<String> = HashSet::new();
        let mut active_merge_sources: HashSet<String> = HashSet::new();
        for obj in items {
            let rid = s(obj, "run");
            if !rid.is_empty() {
                all_by_id.insert(rid.to_string(), obj.clone());
            }
            let par = s(obj, "parent");
            if !par.is_empty() {
                parents.insert(par.to_string());
            }
            if b(obj, "isMerge")
                && matches!(
                    s(obj, "state"),
                    "running" | "waiting" | "starting" | "queued" | "scouting"
                )
            {
                for src in strings(&obj["merge"]["sourceRuns"]) {
                    if !src.is_empty() {
                        active_merge_sources.insert(src);
                    }
                }
            }
        }

        for orig_obj in items {
            let mut obj = orig_obj.clone();
            let rid = s(&obj, "run").to_string();
            if rid.is_empty() || parents.contains(&rid) || replied_parents.contains(&rid) {
                continue;
            }
            let st = s(&obj, "state").to_string();
            let run_mode = s(&obj, "mode").to_string();
            let is_applied = b(&obj, "applied") || !s(&obj, "appliedAt").trim().is_empty();
            let is_cleaned = b(&obj, "cleaned") || st == "cleaned";
            let is_adopted_scout =
                !s(&obj, "scoutAdoptedBy").trim().is_empty() || b(&obj, "scoutAdopted");
            let is_work_closed = !s(&obj, "workClosedAt").trim().is_empty();
            let all_runs_refs: HashMap<String, &Value> = all_runs_by_id
                .iter()
                .map(|(k, v)| (k.clone(), v))
                .collect();
            let empty_parents: HashSet<&str> = HashSet::new();
            let is_replied_by_other =
                is_run_superseded_ref(&obj, "", &empty_parents, &all_runs_refs);
            let is_replied = !s(&obj, "repliedAt").trim().is_empty()
                || !s(&obj, "repliedBy").trim().is_empty()
                || !s(&obj, "continuedBy").trim().is_empty()
                || !s(&obj, "supersededBy").trim().is_empty()
                || is_adopted_scout
                || is_work_closed;
            let is_question = b(&obj, "question") && !is_replied;
            let is_active_state =
                matches!(st.as_str(), "running" | "waiting" | "starting" | "queued" | "scouting");
            if is_cleaned
                || is_applied
                || is_adopted_scout
                || is_replied_by_other
                || (is_work_closed && !is_active_state)
            {
                continue;
            }

            let base_disp = run_label(&obj, &repo.label, repo.is_current);
            let run_caller = get_run_caller(&mut obj);
            let unclaimed_ts = get_run_unclaimed_ts(&obj);
            let wait_secs = unclaimed_ts.map_or(0, |ts| (now - ts).max(0));
            let wait_mins = (wait_secs / 60) as u64;

            // Compute chain IDs and transitive blocked downstream work items for unmerged write runs
            let chain_ids =
                build_chain_ids_for_run(&rid, &obj, &parent_map, repo.repo_root.as_deref(), state);
            let mut owning_wids = Vec::new();
            let wid_meta = s(&obj, "workId").trim();
            if !wid_meta.is_empty() {
                owning_wids.push(wid_meta.to_string());
            }
            let blocked_downstream = if st == "delivered" && run_mode == "write" {
                work::blocked_downstream_in(&work_items, &chain_ids, &owning_wids)
            } else {
                Vec::new()
            };

            let is_deferred_chain = chain_ids.iter().any(|cid| work_fresh_def.contains(cid))
                || work_overlays.defer_for(&rid, wid_meta).is_some();
            let is_expired_def_chain = chain_ids.iter().any(|cid| work_expired_def.contains(cid));
            let is_claimed_chain = chain_ids
                .iter()
                .any(|cid| work_overlays.run_claims.contains_key(cid))
                || work_overlays.claim_for(&rid, wid_meta).is_some();
            if (is_claimed_chain || is_deferred_chain)
                && !matches!(st.as_str(), "running" | "waiting" | "starting" | "queued" | "scouting")
            {
                continue;
            }

            let is_adoptable = liveness.is_adoptable(&run_caller);
            let in_normal_scope = run_belongs_to_scope(&obj, &caller_id);

            // Check stall-chain cross-repo / cross-session penetration (追加 1)
            let zero_change = is_zero_change_delivery(&obj, &all_by_id);
            let is_unmerged_write = st == "delivered" && run_mode == "write" && !zero_change;
            let has_result_read_for_owner_gate = if !s(&obj, "resultReadAt").trim().is_empty() {
                true
            } else {
                let rdir_raw = s(&obj, "dir").trim();
                if !rdir_raw.is_empty() {
                    let meta = json(Path::new(rdir_raw).join("meta.json"));
                    !s(&meta, "resultReadAt").trim().is_empty()
                } else {
                    false
                }
            };
            let is_owner_blocked_chain = is_unmerged_write
                && has_result_read_for_owner_gate
                && ((!wid_meta.is_empty() && work_owner_blocked_wids.contains(wid_meta))
                    || chain_ids
                        .iter()
                        .any(|cid| work_owner_blocked_runs.contains(cid)));
            if is_unmerged_write
                && is_run_verbatim_in_source_head(
                    &obj,
                    repo.repo_root.as_deref(),
                    &mut verbatim_head_cache,
                )
            {
                continue;
            }
            let caller_dead = !run_caller.is_empty() && !liveness.is_alive(&run_caller);
            let stall_penetrates = allow_cross_session
                && is_unmerged_write
                && !blocked_downstream.is_empty()
                && !is_deferred_chain
                && !is_owner_blocked_chain
                && (caller_dead || wait_secs >= stall_penetrate_secs);
            let can_takeover = allow_cross_session
                && repo.is_current
                && !run_caller.is_empty()
                && liveness.can_takeover(&run_caller, unclaimed_ts);
            let adopt_in_scope = allow_cross_session
                && is_adoptable
                && (repo.is_current || liveness.same_terminal(&run_caller));

            if !in_normal_scope && !can_takeover && !adopt_in_scope && !stall_penetrates {
                continue;
            }

            let mut adopt_only = false;
            let mut is_orphan = false;
            let mut disp = base_disp.clone();
            if !in_normal_scope {
                if stall_penetrates {
                    // Cross-session stall-chain penetration: directly blocks active controller!
                    if caller_dead {
                        is_orphan = true;
                    }
                } else if can_takeover {
                    is_orphan = true;
                    disp = format!("[接盘]{base_disp}");
                } else if adopt_in_scope {
                    adopt_only = true;
                } else {
                    continue;
                }
            }

            let mut record_adoptable = || {
                if is_adoptable && adoptable_seen.insert(rid.clone()) {
                    adoptable_runs.push((
                        base_disp.clone(),
                        rid.clone(),
                        repo.repo_root.clone(),
                        repo.is_current,
                    ));
                }
            };

            // 1) Questioning runs -> Tier 1
            if is_question {
                record_adoptable();
                if !adopt_only {
                    covered_run_ids.insert(rid.clone());
                    out_items.push(PendingItem {
                        priority_tier: 1,
                        stall_score: 0,
                        blocked_downstream: Vec::new(),
                        wait_secs,
                        is_orphan,
                        hook_kind: "question",
                        category: "question",
                        category_label: "提问",
                        target_id: rid.clone(),
                        display_name: disp.clone(),
                        repo_root: repo.repo_root.clone(),
                        is_current: repo.is_current,
                        status_text: "等你决定".to_string(),
                        work_id_for_cooldown: None,
                        template: TemplateKind::Question {
                            name: disp,
                            run: rid,
                        },
                    });
                }
                continue;
            }

            // 2) Live runs -> Tier 4 (collected for waiter check)
            if matches!(st.as_str(), "running" | "waiting" | "starting" | "queued" | "scouting") {
                record_adoptable();
                if !adopt_only {
                    if repo.is_current {
                        live_current.push((disp, rid, obj, repo.repo_root.clone()));
                    } else {
                        live_other.push((disp, rid, obj, repo.repo_root.clone()));
                    }
                }
                continue;
            }

            // 3) Unmerged write delivery (non-zero-change)
            if is_unmerged_write {
                if is_run_being_handled(
                    &rid,
                    &obj,
                    repo.repo_root.as_deref(),
                    &applying_procs,
                    &merging_procs,
                    &active_merge_sources,
                    &gate_cwds,
                    &lane_runs,
                ) {
                    continue;
                }
                if is_deferred_chain || is_owner_blocked_chain {
                    continue;
                }
                record_adoptable();
                if adopt_only {
                    continue;
                }
                let reason = build_unmerged_reason(
                    &obj,
                    is_expired_def_chain,
                    &blocked_downstream,
                    wait_mins,
                );
                let stall_score = (blocked_downstream.len() as u64).saturating_mul(wait_mins);
                let status_text = if reason.is_empty() {
                    "已交付未合入".to_string()
                } else {
                    format!("已交付未合入（{reason}）")
                };
                if !blocked_downstream.is_empty() {
                    // Tier 2: Stall-chain blocking unmerged run (always supersedes unread delivery)
                    covered_run_ids.insert(rid.clone());
                    out_items.push(PendingItem {
                        priority_tier: 2,
                        stall_score,
                        blocked_downstream,
                        wait_secs,
                        is_orphan,
                        hook_kind: "unmerged",
                        category: "stall_unmerged",
                        category_label: "卡链未合",
                        target_id: rid.clone(),
                        display_name: disp.clone(),
                        repo_root: repo.repo_root.clone(),
                        is_current: repo.is_current,
                        status_text,
                        work_id_for_cooldown: None,
                        template: TemplateKind::Unmerged {
                            name: disp,
                            run: rid,
                            reason,
                        },
                    });
                } else {
                    // Candidate for Tier 6 (added after unread events so we don't duplicate Tier 4)
                    pending_unmerged_candidates.push(PendingItem {
                        priority_tier: 6,
                        stall_score: 0,
                        blocked_downstream: Vec::new(),
                        wait_secs,
                        is_orphan,
                        hook_kind: "unmerged",
                        category: "unmerged",
                        category_label: "未合入",
                        target_id: rid.clone(),
                        display_name: disp.clone(),
                        repo_root: repo.repo_root.clone(),
                        is_current: repo.is_current,
                        status_text,
                        work_id_for_cooldown: None,
                        template: TemplateKind::Unmerged {
                            name: disp,
                            run: rid,
                            reason,
                        },
                    });
                }
                continue;
            }

            // 4) Other actionable runs (unread answered / unread failed / unread launch_failed /
            //    unread rejected / unread zero-change).
            //    - `launch_failed` is always tracked in both `hook check` (Stop hook) and `hook pending`
            //      so an orphaned dead launcher is never silently missed.
            //    - Other unread actionable states are tracked for `hook pending` fallback.
            let result_read = !s(&obj, "resultReadAt").trim().is_empty();
            let rdir_str = s(&obj, "dir");
            let rdir_path = (!rdir_str.is_empty()).then(|| Path::new(rdir_str));
            if st == "launch_failed" && !adopt_only && mode == EvalMode::Check {
                if let Some(rdir) = rdir_path {
                    let _ = crate::launch::reap_dead_launch(rdir);
                }
            }
            // In `EvalMode::Check` (Stop hook), once `exit_code` exists (from `fail_launch` or
            // `reap_dead_launch`), a `"failed"` event has already been emitted and `collect_unread_events`
            // governs blocking via the caller's read cursor (`wait` / `events --ack` clears it).
            // Only fall back here when `exit_code` is still absent (e.g. unwritable run dir).
            let check_launch_failed_fallback = mode == EvalMode::Check
                && st == "launch_failed"
                && rdir_path.is_none_or(|p| !p.join("exit_code").exists());
            if (mode == EvalMode::Pending || check_launch_failed_fallback)
                && !adopt_only
                && !is_deferred_chain
                && !is_claimed_chain
                && is_run_pending_actionable(
                    &st,
                    &run_mode,
                    is_applied,
                    is_cleaned,
                    is_question,
                    result_read,
                    false,
                    zero_change,
                )
            {
                let status_text = match st.as_str() {
                    "launch_failed" => "启动失败未读",
                    "failed" => "失败未读",
                    "rejected" => "被拒未读",
                    "answered" => "已答复未读",
                    _ => "已交付待看",
                }
                .to_string();
                pending_unread_fallback_runs.push(PendingItem {
                    priority_tier: 4,
                    stall_score: 0,
                    blocked_downstream: Vec::new(),
                    wait_secs,
                    is_orphan,
                    hook_kind: "events",
                    category: "unread_delivery",
                    category_label: if st == "launch_failed" {
                        "启动失败"
                    } else {
                        "未读交付"
                    },
                    target_id: rid.clone(),
                    display_name: disp.clone(),
                    repo_root: repo.repo_root.clone(),
                    is_current: repo.is_current,
                    status_text,
                    work_id_for_cooldown: None,
                    template: TemplateKind::UnreadDelivery {
                        name: disp,
                        run: rid,
                    },
                });
            }
        }
    }

    // ------------------------------------------------------------------
    // 2. Unread alert events past caller's cursor (Tier 3)
    // ------------------------------------------------------------------
    collect_unread_events(
        state,
        cache,
        cwd,
        now,
        orphan_secs,
        mode,
        current_only,
        allow_cross_session,
        &caller_id,
        &cursors_doc,
        &work_by_id,
        &work_overlays,
        &all_runs_by_id,
        &replied_parents,
        &mut liveness,
        &mut covered_run_ids,
        &mut adoptable_runs,
        &mut adoptable_seen,
        &mut verbatim_head_cache,
        &mut out_items,
    );

    // Add Tier 5 unmerged runs that were NOT already emitted as Tier 2 or Tier 3 unread deliveries
    for item in pending_unmerged_candidates {
        if !covered_run_ids.contains(&item.target_id) {
            covered_run_ids.insert(item.target_id.clone());
            out_items.push(item);
        }
    }

    // Include unread fallback runs not already covered by unread events:
    // - In `hook pending` mode: all unread actionable runs.
    // - In `hook check` (Stop hook) mode: `launch_failed` runs (even if launcher died before emitting an event).
    for item in pending_unread_fallback_runs {
        if (mode == EvalMode::Pending || item.category_label == "启动失败")
            && !covered_run_ids.contains(&item.target_id)
        {
            covered_run_ids.insert(item.target_id.clone());
            out_items.push(item);
        }
    }

    // ------------------------------------------------------------------
    // 3. Uncovered live runs -> Tier 4 (`waiter`)
    // ------------------------------------------------------------------
    if !live_current.is_empty() || !live_other.is_empty() {
        let waiters = active_waiters(&procs);
        let locked_inodes = read_locked_inodes();
        let mut uncovered: Vec<(String, String, bool, Option<PathBuf>, Value)> = Vec::new();
        for (disp, rid, obj, rroot) in &live_current {
            let rdir_str = s(obj, "dir");
            let rdir = (!rdir_str.is_empty()).then(|| Path::new(rdir_str));
            if !waiter_covers_run(
                rdir,
                rid,
                obj,
                rroot.as_deref(),
                true,
                &waiters,
                locked_inodes.as_ref(),
            ) {
                uncovered.push((
                    disp.clone(),
                    rid.clone(),
                    true,
                    rdir.map(Path::to_path_buf),
                    obj.clone(),
                ));
            }
        }
        for (disp, rid, obj, rroot) in &live_other {
            let rdir_str = s(obj, "dir");
            let rdir = (!rdir_str.is_empty()).then(|| Path::new(rdir_str));
            if !waiter_covers_run(
                rdir,
                rid,
                obj,
                rroot.as_deref(),
                false,
                &waiters,
                locked_inodes.as_ref(),
            ) {
                uncovered.push((
                    disp.clone(),
                    rid.clone(),
                    false,
                    rdir.map(Path::to_path_buf),
                    obj.clone(),
                ));
            }
        }
        if !uncovered.is_empty() {
            uncovered.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.1.cmp(&b.1)));
            let any_current = uncovered.iter().any(|(_, _, cur, _, _)| *cur);
            let first_name = uncovered[0].0.clone();
            let count = uncovered.len();
            let run_ids: Vec<String> = uncovered
                .iter()
                .take(8)
                .map(|(_, r, _, _, _)| r.clone())
                .collect();
            let target_id = uncovered[0].1.clone();
            let fastest_eta = fastest_waiter_eta(state, now, &uncovered);
            out_items.push(PendingItem {
                priority_tier: 5,
                stall_score: 0,
                blocked_downstream: Vec::new(),
                wait_secs: 0,
                is_orphan: false,
                hook_kind: "waiter",
                category: "waiter",
                category_label: "在跑无人等",
                target_id,
                display_name: first_name.clone(),
                repo_root: None,
                is_current: any_current,
                status_text: format!("等 {count} 个委派在跑，没有挂等待"),
                work_id_for_cooldown: None,
                template: TemplateKind::Waiter {
                    name: first_name,
                    count,
                    any_current,
                    run_ids,
                    fastest_eta,
                },
            });
        }
    }

    // ------------------------------------------------------------------
    // 4. Adoptable runs from dead same-terminal/same-cwd session -> Tier 6
    // ------------------------------------------------------------------
    for (disp, rid, rroot, is_cur) in adoptable_runs {
        if covered_run_ids.contains(&rid) {
            continue;
        }
        out_items.push(PendingItem {
            priority_tier: 7,
            stall_score: 0,
            blocked_downstream: Vec::new(),
            wait_secs: 0,
            is_orphan: true,
            hook_kind: "adopt",
            category: "adopt",
            category_label: "待接手",
            target_id: rid.clone(),
            display_name: disp.clone(),
            repo_root: rroot,
            is_current: is_cur,
            status_text: "原会话已失效，同终端/同目录可接手".to_string(),
            work_id_for_cooldown: None,
            template: TemplateKind::Adopt {
                name: disp,
                run: rid,
            },
        });
    }

    // ------------------------------------------------------------------
    // 5. Work items:
    //    - Blocking `verify` (>= 30m, never gated by has_idle_slot, penetrates cross-repo/session) -> Tier 2
    //    - Non-blocking `verify` (>= 4h, never gated by has_idle_slot) -> Tier 7
    //    - `ready` with brief (>= 8h, gated by has_idle_slot) -> Tier 7
    //    - `ready` missing brief (>= 1h grace period, gated by has_idle_slot) -> Tier 7
    //    - `blocked` items NEVER alert (only the upstream item blocking them alerts).
    // ------------------------------------------------------------------
    let idle_slot = has_idle_slot(state, current_repo.as_deref(), &repo_items, now);
    let remind_map = if mode == EvalMode::Check {
        load_work_remind(state)
    } else {
        BTreeMap::new()
    };
    let caller_key = if caller_id.is_empty() {
        "default"
    } else {
        caller_id.as_str()
    };

    for item in &work_items {
        if item.owner.is_some() || item.id.trim().is_empty() {
            continue;
        }
        if item.active_claim_for_latest_or_item(now).is_some() {
            continue;
        }
        let is_apply_conflict = item.state == "attention" && !item.apply_conflicts.is_empty();
        if !is_apply_conflict && !matches!(item.state.as_str(), "ready" | "verify") {
            continue;
        }
        if out_items
            .iter()
            .any(|p| p.work_id_for_cooldown.as_deref() == Some(item.id.as_str()))
        {
            continue;
        }
        let item_repo_norm = norm_path_str(&item.repo);
        let item_is_current = current_repo_str.is_empty()
            || item_repo_norm.is_empty()
            || item_repo_norm == current_repo_str;
        let item_repo_path =
            (!item.repo.trim().is_empty()).then(|| PathBuf::from(item.repo.trim()));

        let since_raw = if !item.state_since.trim().is_empty() {
            item.state_since.trim()
        } else {
            item.created_at.trim()
        };
        let since_ts = iso_epoch(since_raw);
        let age_secs = since_ts.map_or(0, |ts| (now - ts).max(0));
        let wait_mins = (age_secs / 60) as u64;

        let created_raw = if !item.created_at.trim().is_empty() {
            item.created_at.trim()
        } else {
            item.state_since.trim()
        };
        let created_age_secs = iso_epoch(created_raw).map_or(0, |ts| (now - ts).max(0));

        if mode == EvalMode::Check && !is_apply_conflict {
            if let Some(&last_rem) = remind_map.get(&item.id).and_then(|m| m.get(caller_key)) {
                if (now - last_rem) < cooldown_secs {
                    continue;
                }
            }
        }

        let item_caller = item.caller.trim();
        let title_raw = if item.title.trim().is_empty() {
            item.id.clone()
        } else {
            item.title.replace(['\n', '\r'], " ").trim().to_string()
        };

        if is_apply_conflict {
            let blocked_downstream =
                work::blocked_downstream_in(&work_items, &[], std::slice::from_ref(&item.id));
            let is_blocking = !blocked_downstream.is_empty();
            let is_own_item = !caller_id.is_empty() && item_caller == caller_id;
            if !is_blocking
                && !current_repo_str.is_empty()
                && !item_is_current
                && (current_only || (mode == EvalMode::Check && !is_own_item))
            {
                continue;
            }
            let caller_dead = !item_caller.is_empty() && !liveness.is_alive(item_caller);
            let mut is_orphan = false;
            if item_caller.is_empty() && !allow_cross_session {
                continue;
            }
            if !item_caller.is_empty() && item_caller != caller_id {
                if !allow_cross_session {
                    continue;
                }
                let penetrates = is_blocking && (caller_dead || age_secs >= stall_penetrate_secs);
                if penetrates {
                    is_orphan = caller_dead;
                } else if liveness.can_takeover(item_caller, since_ts) {
                    is_orphan = true;
                } else {
                    continue;
                }
            }
            let priority_tier = if is_blocking { 2 } else { 4 };
            let stall_score = (blocked_downstream.len() as u64).saturating_mul(wait_mins);
            let files_preview = item.apply_conflicts.join("、");
            out_items.push(PendingItem {
                priority_tier,
                stall_score,
                blocked_downstream,
                wait_secs: age_secs,
                is_orphan,
                hook_kind: "work",
                category: "work_apply_conflict",
                category_label: "合入中（有冲突）",
                target_id: item.id.clone(),
                display_name: title_raw.clone(),
                repo_root: item_repo_path,
                is_current: item_is_current,
                status_text: format!("合入中（有冲突）：{files_preview}"),
                work_id_for_cooldown: Some(item.id.clone()),
                template: TemplateKind::WorkApplyConflict {
                    wid: item.id.clone(),
                    title: title_raw,
                    run: item.latest_run_id().map(str::to_string),
                    files: item.apply_conflicts.clone(),
                },
            });
            continue;
        }

        if item.state == "verify" {
            let blocked_downstream =
                work::blocked_downstream_in(&work_items, &[], std::slice::from_ref(&item.id));
            let is_blocking = !blocked_downstream.is_empty();
            let threshold_secs = if is_blocking {
                stall_verify_secs
            } else {
                verify_stale_secs
            };
            if age_secs < threshold_secs {
                continue;
            }
            let is_own_item = !caller_id.is_empty() && item_caller == caller_id;
            if !is_blocking
                && !current_repo_str.is_empty()
                && !item_is_current
                && (current_only || (mode == EvalMode::Check && !is_own_item))
            {
                continue;
            }
            let caller_dead = !item_caller.is_empty() && !liveness.is_alive(item_caller);
            let mut is_orphan = false;
            if item_caller.is_empty() && !allow_cross_session {
                continue;
            }
            if !item_caller.is_empty() && item_caller != caller_id {
                if !allow_cross_session {
                    continue;
                }
                let penetrates = is_blocking && (caller_dead || age_secs >= stall_penetrate_secs);
                if penetrates {
                    is_orphan = caller_dead;
                } else if liveness.can_takeover(item_caller, since_ts) {
                    is_orphan = true;
                } else {
                    continue;
                }
            }
            let is_applied = item.applied && item.apply_conflicts.is_empty();
            let verify_label = if is_applied { "已合入待结项" } else { "待闭环" };
            let stall_score = (blocked_downstream.len() as u64).saturating_mul(wait_mins);
            let (priority_tier, category, category_label, status_text) = if is_blocking {
                let preview = format_downstream_preview(&blocked_downstream);
                (
                    2,
                    "stall_verify",
                    "卡链待闭环",
                    format!(
                        "{verify_label} {} 分钟（挡 {} 个下游：{preview}）",
                        wait_mins,
                        blocked_downstream.len()
                    ),
                )
            } else {
                let hours = age_secs / 3600;
                let st_text = if is_applied && hours == 0 {
                    "已合入待结项".to_string()
                } else {
                    format!("{verify_label} {hours} 小时")
                };
                (8, "work_verify", verify_label, st_text)
            };
            out_items.push(PendingItem {
                priority_tier,
                stall_score,
                blocked_downstream: blocked_downstream.clone(),
                wait_secs: age_secs,
                is_orphan,
                hook_kind: "work",
                category,
                category_label,
                target_id: item.id.clone(),
                display_name: title_raw.clone(),
                repo_root: item_repo_path,
                is_current: item_is_current,
                status_text,
                work_id_for_cooldown: Some(item.id.clone()),
                template: TemplateKind::WorkVerify {
                    wid: item.id.clone(),
                    title: title_raw,
                    wait_secs: age_secs,
                    blocked_downstream,
                    applied: is_applied,
                },
            });
            continue;
        }

        // `ready` items: gated by `has_idle_slot`
        if !idle_slot {
            continue;
        }
        let is_own_item = !caller_id.is_empty() && item_caller == caller_id;
        if !current_repo_str.is_empty()
            && !item_is_current
            && (current_only || (mode == EvalMode::Check && !is_own_item))
        {
            continue;
        }
        let mut is_orphan = false;
        if item_caller.is_empty() && !allow_cross_session {
            continue;
        }
        if !item_caller.is_empty() && item_caller != caller_id {
            if !allow_cross_session || !liveness.can_takeover(item_caller, since_ts) {
                continue;
            }
            is_orphan = true;
        }

        let brief = item.brief.trim();
        if brief.is_empty() {
            // Requirement D: 1h grace period for missing-brief ready items!
            if created_age_secs < missing_brief_grace_secs {
                continue;
            }
            out_items.push(PendingItem {
                priority_tier: 8,
                stall_score: 0,
                blocked_downstream: Vec::new(),
                wait_secs: created_age_secs,
                is_orphan,
                hook_kind: "work",
                category: "work_missing_brief",
                category_label: "缺说明",
                target_id: item.id.clone(),
                display_name: title_raw.clone(),
                repo_root: item_repo_path,
                is_current: item_is_current,
                status_text: "没有任务说明".to_string(),
                work_id_for_cooldown: Some(item.id.clone()),
                template: TemplateKind::WorkMissingBrief {
                    wid: item.id.clone(),
                    title: title_raw,
                },
            });
        } else if age_secs >= ready_stale_secs {
            let hours = (age_secs / 3600) as u64;
            out_items.push(PendingItem {
                priority_tier: 8,
                stall_score: 0,
                blocked_downstream: Vec::new(),
                wait_secs: age_secs,
                is_orphan,
                hook_kind: "work",
                category: "work_ready",
                category_label: "就绪未派",
                target_id: item.id.clone(),
                display_name: title_raw.clone(),
                repo_root: item_repo_path,
                is_current: item_is_current,
                status_text: format!("就绪 {hours} 小时没派"),
                work_id_for_cooldown: Some(item.id.clone()),
                template: TemplateKind::WorkReady {
                    wid: item.id.clone(),
                    title: title_raw,
                    hours,
                    brief: brief.to_string(),
                },
            });
        }
    }


    // ------------------------------------------------------------------
    // 5b. Owner drop directory pending files (zero-lock, metadata-only lstat)
    //     - Tier 2 when any matched Q/D item blocks >= 1 downstream work item
    //     - Tier 3 otherwise (grouped per repository, 1 summary item per repo)
    // ------------------------------------------------------------------
    {
        let has_caller_cursor =
            !caller_id.is_empty() && cursors_doc["callers"][&caller_id].is_object();
        let is_new_caller = !caller_id.is_empty() && !has_caller_cursor;
        let cursor_entry = if has_caller_cursor {
            &cursors_doc["callers"][&caller_id]
        } else if cursors_doc["default"].is_object() {
            &cursors_doc["default"]
        } else {
            &Value::Null
        };
        let cursor_seq = cursor_entry["seq"].as_u64().unwrap_or(0);
        let new_caller_window_secs =
            (orphan_secs as i64).saturating_add(18 * 3600).max(NEW_CALLER_EVENT_WINDOW_SECS);
        let new_caller_alert_floor = if is_new_caller {
            new_caller_event_floors(&cursors_doc, crate::events::latest_seq_in(state)).1
        } else {
            cursor_seq
        };
        let drop_snap = crate::owner_drop::inspect_readonly(state, &work_items, current_repo.as_deref());
        let mut by_repo: BTreeMap<String, Vec<crate::owner_drop::PendingDrop>> = BTreeMap::new();
        for d in drop_snap.pending {
            if !allow_cross_session {
                continue;
            }
            if d.seen_seq > 0 && d.seen_seq <= cursor_seq {
                continue;
            }
            if is_new_caller
                && d.seen_seq > 0
                && d.seen_seq <= new_caller_alert_floor
                && (now - d.mtime_sec()) >= new_caller_window_secs
            {
                continue;
            }
            let drop_repo_norm = norm_path_str(&d.repo);
            let drop_is_current = !current_repo_str.is_empty() && drop_repo_norm == current_repo_str;
            if !drop_is_current && current_only {
                continue;
            }
            by_repo.entry(d.repo.clone()).or_default().push(d);
        }

        for (repo_key, mut drops) in by_repo {
            if drops.is_empty() {
                continue;
            }
            let drop_repo_norm = norm_path_str(&repo_key);
            let drop_is_current =
                !current_repo_str.is_empty() && drop_repo_norm == current_repo_str;
            let repo_label = drops[0].repo_label.clone();
            let repo_prefix = if drop_is_current || repo_label.is_empty() {
                String::new()
            } else {
                format!("【{repo_label}】")
            };

            let mut all_blocked_set: HashSet<String> = HashSet::new();
            let mut drop_blocks: HashMap<String, Vec<String>> = HashMap::new();
            for d in &drops {
                let mut blk = Vec::new();
                for qid in &d.matched_ids {
                    for down in work::blocked_downstream_in(&work_items, &[], std::slice::from_ref(qid)) {
                        all_blocked_set.insert(down.clone());
                        if !blk.contains(&down) {
                            blk.push(down);
                        }
                    }
                }
                drop_blocks.insert(d.rel_path.clone(), blk);
            }
            let mut blocked_downstream: Vec<String> = all_blocked_set.into_iter().collect();
            blocked_downstream.sort();

            drops.sort_by(|a, b| {
                let a_blk = drop_blocks.get(&a.rel_path).map_or(0, Vec::len);
                let b_blk = drop_blocks.get(&b.rel_path).map_or(0, Vec::len);
                b_blk
                    .cmp(&a_blk)
                    .then_with(|| (!b.matched_ids.is_empty()).cmp(&(!a.matched_ids.is_empty())))
                    .then_with(|| b.mtime_ns.cmp(&a.mtime_ns))
                    .then_with(|| a.rel_path.cmp(&b.rel_path))
            });

            let count = drops.len();
            let primary = &drops[0];
            let matched_qid = primary.matched_ids.first().cloned();
            let matched_title = matched_qid
                .as_deref()
                .and_then(|qid| work_by_id.get(qid))
                .map(|w| w.title.replace(['\n', '\r'], " ").trim().to_string());
            let size_text = crate::owner_drop::format_size_human(primary.size);
            let time_text = primary.local_time_short();
            let wait_secs = (now - primary.mtime_sec()).max(0);
            let wait_mins = (wait_secs / 60) as u64;
            let is_blocking = !blocked_downstream.is_empty();
            let owns_drop = !caller_id.is_empty()
                && drops.iter().any(|d| {
                    d.matched_ids.iter().any(|qid| {
                        work_by_id
                            .get(qid.as_str())
                            .is_some_and(|w| w.caller.trim() == caller_id)
                    }) || d.sole_open_act_id.as_deref().is_some_and(|sid| {
                        work_by_id
                            .get(sid)
                            .is_some_and(|w| w.caller.trim() == caller_id)
                    })
                });
            if !is_blocking
                && mode == EvalMode::Check
                && !current_repo_str.is_empty()
                && !drop_is_current
                && !owns_drop
            {
                continue;
            }
            let (priority_tier, category, category_label, stall_score) = if is_blocking {
                (
                    2,
                    "stall_owner_drop",
                    "卡链交接",
                    (blocked_downstream.len() as u64).saturating_mul(wait_mins.max(1)),
                )
            } else {
                (4, "owner_drop", "交接投递", 0)
            };
            let display_name = if count > 1 {
                format!("{repo_prefix}{} 等 {count} 个文件", primary.rel_path)
            } else {
                format!("{repo_prefix}{}", primary.rel_path)
            };
            let status_text = if let Some(ref qid) = matched_qid {
                format!("{size_text}，{time_text}，可能对应 [{qid}]")
            } else if let Some(ref sid) = primary.sole_open_act_id {
                format!("{size_text}，{time_text}，本仓待动手项：{sid}")
            } else {
                format!("{size_text}，{time_text}")
            };

            out_items.push(PendingItem {
                priority_tier,
                stall_score,
                blocked_downstream,
                wait_secs,
                is_orphan: false,
                hook_kind: "owner_drop",
                category,
                category_label,
                target_id: primary.rel_path.clone(),
                display_name,
                repo_root: Some(PathBuf::from(&repo_key)),
                is_current: drop_is_current,
                status_text,
                work_id_for_cooldown: None,
                template: TemplateKind::OwnerDrop {
                    repo_prefix,
                    primary_path: primary.rel_path.clone(),
                    count,
                    size_text,
                    time_text,
                    matched_qid,
                    matched_title,
                    sole_open_act_id: primary.sole_open_act_id.clone(),
                },
            });
        }
    }

    // ------------------------------------------------------------------
    // 5b. Colab idle guard (strictly read-only local cache file, P13)
    //     Tier 0: burning remote GPU credits while idle (dead PID / stale
    //     log > 5m / orphan assignment > 2m). Missing file is silently skipped.
    // ------------------------------------------------------------------
    let colab_snap_opt = crate::colab::inspect_readonly_in(cache, now);
    if let Some(ref colab_snap) = colab_snap_opt {
        for alert in &colab_snap.idle_alerts {
            let rate_str = alert.format_rate();
            let target_id = alert
                .session
                .clone()
                .unwrap_or_else(|| format!("colab-{}", alert.reason_code));
            let display_name = format!(
                "{} 空转 {}m ({} CU/h)",
                alert.gpu, alert.idle_mins, rate_str
            );
            out_items.push(PendingItem {
                priority_tier: 0,
                stall_score: u64::MAX / 2,
                blocked_downstream: Vec::new(),
                wait_secs: (alert.idle_mins as i64).saturating_mul(60),
                is_orphan: false,
                hook_kind: "colab_idle",
                category: "colab_idle",
                category_label: "Colab 空转",
                target_id,
                display_name,
                repo_root: None,
                is_current: true,
                status_text: alert.reason_text.clone(),
                work_id_for_cooldown: None,
                template: TemplateKind::ColabIdle {
                    gpu: alert.gpu.clone(),
                    idle_mins: alert.idle_mins,
                    rate: rate_str,
                    session: alert.session.clone(),
                    reason: alert.reason_text.clone(),
                },
            });
        }
    }

    // ------------------------------------------------------------------
    // 5b-auth. Account login-expired guard (`agy` + `colab`, read-only).
    //     Reports each newly expired account (`<provider>:<id>:<authFailedEpoch>`)
    //     once per Stop Hook caller (`auth-remind.json` dedup) and always in
    //     `hook pending`; automatically disappears once re-login clears `authFailedEpoch`.
    // ------------------------------------------------------------------
    let mut active_auth_fail_keys: BTreeSet<String> = BTreeSet::new();
    {
        let auth_remind = if mode == EvalMode::Check {
            load_auth_remind(state)
        } else {
            BTreeMap::new()
        };
        for af in crate::agy_accounts::detect_auth_failures_in(state) {
            let dedup_key = format!("agy:{}:{}", af.id, af.auth_failed_epoch);
            active_auth_fail_keys.insert(dedup_key.clone());
            if mode == EvalMode::Check
                && auth_remind
                    .get(&dedup_key)
                    .and_then(|m| m.get(caller_key))
                    .is_some()
            {
                continue;
            }
            let login_cmd = format!("delegate agy login {}", af.id);
            let reason = af
                .last_error
                .unwrap_or_else(|| "登录已失效".to_string());
            let wait_secs = (now - af.auth_failed_epoch).max(0);
            out_items.push(PendingItem {
                priority_tier: 0,
                stall_score: u64::MAX / 4,
                blocked_downstream: Vec::new(),
                wait_secs,
                is_orphan: false,
                hook_kind: "auth_failed",
                category: "auth_failed",
                category_label: "账号登录失效",
                target_id: format!("agy:{}", af.id),
                display_name: format!("agy 账号 {}", af.id),
                repo_root: None,
                is_current: true,
                status_text: "登录已失效".to_string(),
                work_id_for_cooldown: None,
                template: TemplateKind::AuthFailed {
                    provider: "agy".to_string(),
                    account: af.id,
                    login_cmd,
                    reason,
                    auth_failed_epoch: af.auth_failed_epoch,
                    dedup_key,
                },
            });
        }
        if let Some(ref colab_snap) = colab_snap_opt {
            for af in &colab_snap.auth_failures {
                let acct = af.display_account().to_string();
                let dedup_key = format!("colab:{acct}:{}", af.auth_failed_epoch);
                active_auth_fail_keys.insert(dedup_key.clone());
                if mode == EvalMode::Check
                    && auth_remind
                        .get(&dedup_key)
                        .and_then(|m| m.get(caller_key))
                        .is_some()
                {
                    continue;
                }
                let login_cmd = af.login_command();
                let reason = af
                    .last_error
                    .clone()
                    .unwrap_or_else(|| "登录已失效".to_string());
                let wait_secs = (now - af.auth_failed_epoch).max(0);
                out_items.push(PendingItem {
                    priority_tier: 0,
                    stall_score: u64::MAX / 4,
                    blocked_downstream: Vec::new(),
                    wait_secs,
                    is_orphan: false,
                    hook_kind: "auth_failed",
                    category: "auth_failed",
                    category_label: "账号登录失效",
                    target_id: format!("colab:{acct}"),
                    display_name: format!("Colab 账号 {acct}"),
                    repo_root: None,
                    is_current: true,
                    status_text: "登录已失效".to_string(),
                    work_id_for_cooldown: None,
                    template: TemplateKind::AuthFailed {
                        provider: "colab".to_string(),
                        account: acct,
                        login_cmd,
                        reason,
                        auth_failed_epoch: af.auth_failed_epoch,
                        dedup_key,
                    },
                });
            }
        }
    }

    // ------------------------------------------------------------------
    // 5c. Repository external tables (`.delegate.json` `"tables"`)
    //     Strictly zero-subprocess, zero-lock, read-only JSON snapshots.
    //     - Stale snapshots suppress all `alerts[]`.
    //     - Unused delegate sessions (`!allow_cross_session`) silently pass.
    //     - `EvalMode::Check` isolates to current repo or alerts whose `workId`
    //       belongs to current caller (or high alerts blocking downstream >= 30m).
    //     - Active `work claim` on `alert.workId` exempts the alert.
    //     - `high` (with config `hook == "high"`) -> Tier 3 (after stall, before unread/waiter).
    //     - `normal` -> Tier 8 (shared with low-priority work reminders, default 6h cooldown).
    // ------------------------------------------------------------------
    let mut table_warnings: Vec<Value> = Vec::new();
    let mut fresh_table_keys: BTreeSet<String> = BTreeSet::new();
    let mut active_table_alert_keys: BTreeSet<String> = BTreeSet::new();
    {
        let discovered_roots: Vec<PathBuf> = repo_items
            .iter()
            .filter_map(|(r, _)| r.repo_root.clone())
            .collect();
        let table_repos = crate::tables::collect_target_repos(
            state,
            &work_items,
            current_repo.as_deref(),
            &discovered_roots,
        );
        let loaded_tables = crate::tables::inspect_repos_readonly(&table_repos, now);
        if !loaded_tables.is_empty() {
            let table_remind = crate::tables::TableRemindState::load(state);
            for lt in loaded_tables {
                match lt.state {
                    crate::tables::TableLoadState::Missing => {}
                    crate::tables::TableLoadState::Invalid { ref reason } => {
                        table_warnings.push(json!({
                            "id": lt.config.id,
                            "title": lt.config.title,
                            "repo": lt.repo_key,
                            "repoLabel": lt.repo_label,
                            "snapshotPath": lt.config.snapshot_path,
                            "error": reason,
                        }));
                    }
                    crate::tables::TableLoadState::Ok(ref snap) => {
                        if snap.is_stale {
                            continue;
                        }
                        fresh_table_keys.insert(lt.table_key());
                        for alert in &snap.alerts {
                            let full_alert_key = crate::tables::alert_key(
                                &lt.repo_key,
                                &lt.config.id,
                                &alert.id,
                            );
                            active_table_alert_keys.insert(full_alert_key.clone());

                            if !allow_cross_session {
                                continue;
                            }
                            let Some(eff_sev) = lt.config.hook.effective_severity(&alert.severity)
                            else {
                                continue;
                            };
                            if table_remind.is_snoozed(&lt.repo_key, &lt.config.id, &alert.id, now)
                            {
                                continue;
                            }
                            let bound_work = alert
                                .work_id
                                .as_deref()
                                .and_then(|wid| work_by_id.get(wid).copied());
                            if bound_work
                                .is_some_and(|w| w.active_claim_for_latest_or_item(now).is_some())
                            {
                                continue;
                            }

                            let table_is_current = current_repo_str.is_empty()
                                || lt.repo_key == current_repo_str;
                            let bound_to_caller = !caller_id.is_empty()
                                && bound_work.is_some_and(|w| w.caller.trim() == caller_id);
                            let blocking_penetrate = eff_sev == "high"
                                && bound_work.is_some_and(|w| {
                                    let bd = work::blocked_downstream_in(
                                        &work_items,
                                        &[],
                                        std::slice::from_ref(&w.id),
                                    );
                                    if bd.is_empty() {
                                        return false;
                                    }
                                    let wc = w.caller.trim();
                                    let dead = !wc.is_empty() && !liveness.is_alive(wc);
                                    let since = if !w.state_since.trim().is_empty() {
                                        w.state_since.trim()
                                    } else {
                                        w.created_at.trim()
                                    };
                                    let age = iso_epoch(since).map_or(0, |ts| (now - ts).max(0));
                                    dead || age >= stall_penetrate_secs
                                });

                            if !current_repo_str.is_empty() && !table_is_current {
                                if current_only {
                                    continue;
                                }
                                if mode == EvalMode::Check
                                    && !bound_to_caller
                                    && !blocking_penetrate
                                {
                                    continue;
                                }
                            }

                            if mode == EvalMode::Check {
                                let eff_cd = alert.cooldown_seconds.unwrap_or_else(|| {
                                    if eff_sev == "high" {
                                        crate::tables::DEFAULT_HIGH_COOLDOWN_SECONDS
                                    } else {
                                        crate::tables::DEFAULT_NORMAL_COOLDOWN_SECONDS
                                    }
                                });
                                if table_remind.is_in_cooldown(
                                    &lt.repo_key,
                                    &lt.config.id,
                                    &alert.id,
                                    caller_key,
                                    eff_cd,
                                    now,
                                ) {
                                    continue;
                                }
                            }

                            let priority_tier = if eff_sev == "high" { 3 } else { 8 };
                            let (category, category_label) = if eff_sev == "high" {
                                ("table_high", "外挂表告警")
                            } else {
                                ("table_normal", "外挂表")
                            };
                            let repo_prefix = if table_is_current || lt.repo_label.is_empty() {
                                String::new()
                            } else {
                                format!("【{}】", lt.repo_label)
                            };
                            let display_name = format!("{repo_prefix}[{}]", lt.config.title);
                            let token = crate::tables::hook_token(&lt.config.id, &alert.id);
                            out_items.push(PendingItem {
                                priority_tier,
                                stall_score: 0,
                                blocked_downstream: Vec::new(),
                                wait_secs: snap.age_seconds,
                                is_orphan: false,
                                hook_kind: "table",
                                category,
                                category_label,
                                target_id: token,
                                display_name,
                                repo_root: Some(lt.repo_root.clone()),
                                is_current: table_is_current,
                                status_text: alert.message.clone(),
                                work_id_for_cooldown: None,
                                template: TemplateKind::TableAlert {
                                    table_id: lt.config.id.clone(),
                                    table_title: lt.config.title.clone(),
                                    alert_id: alert.id.clone(),
                                    severity: eff_sev.to_string(),
                                    message: alert.message.clone(),
                                    next: alert.next.clone(),
                                    work_id: alert.work_id.clone(),
                                    detail_path: alert.detail_path.clone(),
                                    repo_prefix,
                                    cooldown_key: full_alert_key,
                                },
                            });
                        }
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // 6. Deterministic priority ordering
    //    Tier 0: Colab idle GPU guard (real credit burn)
    //    Tier 1: question
    //    Tier 2: stall-chain blocking items (highest stall_score first)
    //    Tier 3: external table high-severity alerts (`table_high`)
    //    Tier 4: unread deliveries, unread alert events & non-blocking owner drops
    //    Tier 5: uncovered live runs (waiter)
    //    Tier 6: non-blocking unmerged write runs
    //    Tier 7: adoptable dead-caller runs
    //    Tier 8: work items & external table normal alerts (`table_normal`)
    // ------------------------------------------------------------------
    out_items.sort_by(|a, b| {
        a.priority_tier
            .cmp(&b.priority_tier)
            .then_with(|| b.stall_score.cmp(&a.stall_score))
            .then_with(|| b.blocked_downstream.len().cmp(&a.blocked_downstream.len()))
            .then_with(|| a.is_orphan.cmp(&b.is_orphan))
            .then_with(|| b.wait_secs.cmp(&a.wait_secs))
            .then_with(|| a.target_id.cmp(&b.target_id))
    });

    EvalOutput {
        items: out_items,
        claimed_items,
        pending_runs,
        controller_pending_runs: pending_split.active_pending,
        stale_pending_runs: pending_split.stale_pending,
        caller_id,
        allow_cross_session,
        table_warnings,
        fresh_table_keys,
        active_table_alert_keys,
        active_auth_fail_keys,
    }
}

/// Compute `(non_own_seq_floor, non_own_alert_seq_floor)` for a caller not yet recorded in
/// `cursors["callers"]`.
/// - `non_own_seq_floor`: baseline floor for non-own events (`default.seq`, lifted to
///   `latest_seq - NEW_CALLER_MAX_SEQ_LAG` when `default.seq` lags far behind `events.jsonl`).
/// - `non_own_alert_seq_floor`: floor for non-own non-delivery alerts (`work_ready`,
///   `queue_paused`, `needs_attention`, etc., which emit `delegate events --since`), also lifted
///   to the highest cursor among existing callers so a new session does not inherit ancient
///   alerts already read by prior sessions when `default` stayed frozen at an old seq.
fn new_caller_event_floors(cursors_doc: &Value, latest_seq: u64) -> (u64, u64) {
    let default_seq = cursors_doc["default"]["seq"].as_u64().unwrap_or(0);
    let tail_floor = latest_seq.saturating_sub(NEW_CALLER_MAX_SEQ_LAG);
    let non_own_seq_floor = default_seq.max(tail_floor);
    let max_other_caller_seq = cursors_doc["callers"]
        .as_object()
        .map(|m| {
            m.values()
                .filter_map(|v| v["seq"].as_u64())
                .max()
                .unwrap_or(0)
        })
        .unwrap_or(0);
    let non_own_alert_seq_floor = non_own_seq_floor.max(max_other_caller_seq);
    (non_own_seq_floor, non_own_alert_seq_floor)
}

fn event_belongs_to_caller(
    ev: &Value,
    caller_id: &str,
    all_runs_by_id: &HashMap<String, Value>,
    work_by_id: &HashMap<String, &WorkItem>,
) -> bool {
    if caller_id.is_empty() {
        return false;
    }
    let rid = s(ev, "run").trim();
    if !rid.is_empty() {
        if let Some(ro) = all_runs_by_id.get(rid) {
            if get_run_caller_readonly(ro) == caller_id {
                return true;
            }
        }
    }
    let wid = s(&ev["payload"], "workId").trim();
    if !wid.is_empty() {
        if let Some(w) = work_by_id.get(wid) {
            if w.caller.trim() == caller_id {
                return true;
            }
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn collect_unread_events(
    state: &Path,
    cache: &Path,
    cwd: &str,
    now: i64,
    orphan_secs: f64,
    mode: EvalMode,
    current_only: bool,
    allow_cross_session: bool,
    caller_id: &str,
    cursors_doc: &Value,
    work_by_id: &HashMap<String, &WorkItem>,
    work_overlays: &work::ActiveRunOverlays,
    all_runs_by_id: &HashMap<String, Value>,
    replied_parents: &HashSet<String>,
    liveness: &mut CallerLivenessChecker,
    covered_run_ids: &mut HashSet<String>,
    adoptable_runs: &mut Vec<(String, String, Option<PathBuf>, bool)>,
    adoptable_seen: &mut HashSet<String>,
    verbatim_head_cache: &mut HashMap<String, bool>,
    out_items: &mut Vec<PendingItem>,
) {
    let events_file = state.join("events.jsonl");
    let Ok(fh) = OpenOptions::new().read(true).open(&events_file) else {
        return;
    };

    let has_caller_cursor = !caller_id.is_empty() && cursors_doc["callers"][caller_id].is_object();
    let is_new_caller = !caller_id.is_empty() && !has_caller_cursor;
    let entry = if has_caller_cursor {
        &cursors_doc["callers"][caller_id]
    } else if cursors_doc["default"].is_object() {
        &cursors_doc["default"]
    } else {
        &Value::Null
    };
    let cursor_seq = entry["seq"].as_u64().unwrap_or(0);
    let (new_caller_non_own_floor, new_caller_alert_floor) = if is_new_caller {
        new_caller_event_floors(cursors_doc, crate::events::latest_seq_in(state))
    } else {
        (cursor_seq, cursor_seq)
    };
    let new_caller_window_secs =
        (orphan_secs as i64).saturating_add(18 * 3600).max(NEW_CALLER_EVENT_WINDOW_SECS);
    let new_caller_cutoff_ts = now.saturating_sub(new_caller_window_secs);
    let mut read_runs: HashMap<String, u64> = HashMap::new();
    if let Some(rr) = entry["readRuns"].as_object() {
        for (k, v) in rr {
            if let Some(seq) = v.as_u64() {
                read_runs.insert(k.clone(), seq);
            }
        }
    }

    let current_repo_str = git_toplevel_pure(cwd).map(|p| norm_path_str(&p.to_string_lossy()));

    let mut candidates: Vec<(u64, Value, bool)> = Vec::new();
    let mut resolving = ResolvingSeqs::default();

    for line in BufReader::new(fh).lines().map_while(Result::ok) {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let Ok(ev) = serde_json::from_str::<Value>(t) else {
            continue;
        };
        if !ev.is_object() {
            continue;
        }
        let Some(seq) = ev["seq"].as_u64() else {
            continue;
        };
        if !is_new_caller && seq <= cursor_seq {
            continue;
        }
        let kind = s(&ev, "kind");
        let pl = &ev["payload"];
        let run_id = s(&ev, "run").trim();

        match kind {
            "applied" => ResolvingSeqs::bump(&mut resolving.applied, run_id, seq),
            "cleaned" => ResolvingSeqs::bump(&mut resolving.cleaned, run_id, seq),
            "stopped" => ResolvingSeqs::bump(&mut resolving.stopped, run_id, seq),
            "delivered" | "rejected" | "failed" | "question" => {
                ResolvingSeqs::bump(&mut resolving.terminal, run_id, seq);
            }
            "premerge_ready" => ResolvingSeqs::bump(&mut resolving.premerge_ready, run_id, seq),
            "review_verdict" if s(pl, "verdict") == "PASS" => {
                ResolvingSeqs::bump(&mut resolving.review_pass, run_id, seq);
            }
            "started" => {
                let par = s(pl, "parent").trim();
                if !par.is_empty() {
                    ResolvingSeqs::bump(&mut resolving.replied, par, seq);
                }
            }
            _ => {}
        }

        let is_alert = UNREAD_ALERT_KINDS.contains(&kind)
            || (kind == "review_verdict" && s(pl, "verdict") == "NEEDS_CONTROLLER");
        if !is_alert {
            continue;
        }
        if is_new_caller && !event_belongs_to_caller(&ev, caller_id, all_runs_by_id, work_by_id) {
            let is_run_delivery_or_question =
                matches!(kind, "delivered" | "failed" | "rejected" | "question")
                    && !run_id.is_empty();
            let floor = if is_run_delivery_or_question {
                new_caller_non_own_floor
            } else {
                new_caller_alert_floor
            };
            if seq <= floor {
                continue;
            }
            if iso_epoch(s(&ev, "at")).is_some_and(|ts| ts < new_caller_cutoff_ts) {
                continue;
            }
        }
        let ev_repo_norm = norm_path_str(s(&ev, "repo"));
        let ev_is_current = current_repo_str
            .as_deref()
            .is_some_and(|cur| !ev_repo_norm.is_empty() && ev_repo_norm == cur);
        if current_only && current_repo_str.is_some() && !ev_is_current {
            continue;
        }
        let is_non_run_event = run_id.is_empty()
            || matches!(
                kind,
                "work_ready"
                    | "work_defer_expired"
                    | "work_stale"
                    | "queue_paused"
                    | "needs_attention"
            );
        if mode == EvalMode::Check
            && current_repo_str.is_some()
            && !ev_repo_norm.is_empty()
            && !ev_is_current
            && is_non_run_event
            && !event_belongs_to_caller(&ev, caller_id, all_runs_by_id, work_by_id)
        {
            continue;
        }
        if !run_id.is_empty() && !ev_is_current {
            if let Some(run_obj) = all_runs_by_id.get(run_id) {
                if !run_belongs_to_scope(run_obj, caller_id) {
                    let rc = get_run_caller_readonly(run_obj);
                    if !(liveness.is_adoptable(&rc) && liveness.same_terminal(&rc)) {
                        continue;
                    }
                }
            }
        }
        if !run_id.is_empty() && read_runs.get(run_id).is_some_and(|&rseq| seq <= rseq) {
            continue;
        }
        candidates.push((seq, ev, ev_is_current));
    }

    if candidates.is_empty() {
        return;
    }

    let need_queue = candidates
        .iter()
        .any(|(_, ev, _)| s(ev, "kind") == "queue_paused");
    let queue_items_by_name = if need_queue {
        load_queue_items_by_name(state)
    } else {
        None
    };

    let mut seen_event_keys: HashSet<String> = HashSet::new();

    for (seq, ev, ev_is_current) in candidates {
        if is_alert_event_stale(
            &ev,
            seq,
            now,
            work_by_id,
            work_overlays,
            all_runs_by_id,
            replied_parents,
            &resolving,
            queue_items_by_name.as_ref(),
            cache,
            verbatim_head_cache,
        ) {
            continue;
        }
        let kind = s(&ev, "kind");
        let pl = &ev["payload"];
        let rid = s(&ev, "run").trim().to_string();
        let ev_repo_path = {
            let r = s(&ev, "repo").trim();
            (!r.is_empty()).then(|| PathBuf::from(r))
        };
        let ev_ts = iso_epoch(s(&ev, "at"));

        let mut is_orphan = false;
        if kind == "work_stale" {
            let wid = s(pl, "workId").trim();
            if let Some(w) = (!wid.is_empty()).then(|| work_by_id.get(wid)).flatten() {
                let w_caller = w.caller.trim();
                if w_caller.is_empty() && !allow_cross_session {
                    continue;
                }
                if !w_caller.is_empty() && w_caller != caller_id {
                    let since_ts = iso_epoch(w.state_since.trim()).or(ev_ts);
                    if allow_cross_session && liveness.can_takeover(w_caller, since_ts) {
                        is_orphan = true;
                    } else {
                        continue;
                    }
                }
            } else if !allow_cross_session {
                continue;
            }
        } else if !rid.is_empty() && !matches!(kind, "work_ready" | "work_defer_expired") {
            if let Some(run_obj) = all_runs_by_id.get(&rid) {
                let run_caller = get_run_caller_readonly(run_obj);
                if run_caller.is_empty() && !allow_cross_session {
                    continue;
                }
                if !run_caller.is_empty() && run_caller != caller_id {
                    if !allow_cross_session {
                        continue;
                    }
                    let adoptable = liveness.is_adoptable(&run_caller);
                    if !ev_is_current && !(adoptable && liveness.same_terminal(&run_caller)) {
                        continue;
                    }
                    if adoptable && adoptable_seen.insert(rid.clone()) {
                        let raw_name = {
                            let n = s(pl, "name");
                            if !n.is_empty() {
                                n
                            } else {
                                let rn = s(run_obj, "name");
                                if !rn.is_empty() {
                                    rn
                                } else {
                                    rid.as_str()
                                }
                            }
                        };
                        adoptable_runs.push((
                            strip_reply_prefixes(raw_name),
                            rid.clone(),
                            ev_repo_path.clone(),
                            ev_is_current,
                        ));
                    }
                    let ts = ev_ts.or_else(|| get_run_unclaimed_ts(run_obj));
                    if ev_is_current && liveness.can_takeover(&run_caller, ts) {
                        is_orphan = true;
                    } else {
                        continue;
                    }
                }
            } else if !allow_cross_session {
                continue;
            }
        } else if !allow_cross_session {
            continue;
        }

        // Deduplicate against runs already emitted in Tier 1 (question) or Tier 2 (stall_unmerged)
        if !rid.is_empty() && covered_run_ids.contains(&rid) {
            continue;
        }

        let wait_secs = ev_ts.map_or(0, |t| (now - t).max(0));
        let raw_name = {
            let n = s(pl, "name");
            if !n.is_empty() {
                n.to_string()
            } else {
                let qn = s(pl, "queueName");
                if !qn.is_empty() {
                    qn.to_string()
                } else if !rid.is_empty() {
                    rid.clone()
                } else {
                    "?".to_string()
                }
            }
        };
        let clean_name = strip_reply_prefixes(&raw_name.replace(['\n', '\r'], " "));
        let repo_label = ev_repo_path
            .as_deref()
            .and_then(Path::file_name)
            .and_then(|n| n.to_str())
            .unwrap_or("");
        let base_disp = if ev_is_current || repo_label.is_empty() {
            clean_name.clone()
        } else {
            format!("【{repo_label}】{clean_name}")
        };
        let disp = if is_orphan {
            format!("[接盘]{base_disp}")
        } else {
            base_disp
        };

        if matches!(kind, "delivered" | "failed" | "rejected") && !rid.is_empty() {
            covered_run_ids.insert(rid.clone());
            out_items.push(PendingItem {
                priority_tier: 4,
                stall_score: 0,
                blocked_downstream: Vec::new(),
                wait_secs,
                is_orphan,
                hook_kind: "events",
                category: "unread_delivery",
                category_label: "未读交付",
                target_id: rid.clone(),
                display_name: disp.clone(),
                repo_root: ev_repo_path,
                is_current: ev_is_current,
                status_text: "已交付待看".to_string(),
                work_id_for_cooldown: None,
                template: TemplateKind::UnreadDelivery {
                    name: disp,
                    run: rid,
                },
            });
            continue;
        }

        if kind == "question" && !rid.is_empty() {
            covered_run_ids.insert(rid.clone());
            out_items.push(PendingItem {
                priority_tier: 1,
                stall_score: 0,
                blocked_downstream: Vec::new(),
                wait_secs,
                is_orphan,
                hook_kind: "question",
                category: "question",
                category_label: "提问",
                target_id: rid.clone(),
                display_name: disp.clone(),
                repo_root: ev_repo_path,
                is_current: ev_is_current,
                status_text: "等你决定".to_string(),
                work_id_for_cooldown: None,
                template: TemplateKind::Question {
                    name: disp,
                    run: rid,
                },
            });
            continue;
        }

        // Other alert events (`work_ready`, `queue_paused`, `needs_attention`, `review_verdict`, ...)
        let wid = s(pl, "workId").trim();
        if matches!(kind, "work_stale" | "work_defer_expired") && !wid.is_empty() {
            if let Some(w) = work_by_id.get(wid) {
                if w.state == "verify" && w.applied && w.apply_conflicts.is_empty() {
                    let dedup_key = format!("work_verify:{wid}");
                    if !seen_event_keys.insert(dedup_key) {
                        continue;
                    }
                    let title_raw = if w.title.trim().is_empty() {
                        w.id.clone()
                    } else {
                        w.title.replace(['\n', '\r'], " ").trim().to_string()
                    };
                    let since_raw = if !w.state_since.trim().is_empty() {
                        w.state_since.trim()
                    } else {
                        w.created_at.trim()
                    };
                    let age_secs = iso_epoch(since_raw).map_or(wait_secs, |ts| (now - ts).max(0));
                    let hours = age_secs / 3600;
                    let status_text = if hours == 0 {
                        "已合入待结项".to_string()
                    } else {
                        format!("已合入待结项 {hours} 小时")
                    };
                    out_items.push(PendingItem {
                        priority_tier: 4,
                        stall_score: 0,
                        blocked_downstream: Vec::new(),
                        wait_secs: age_secs,
                        is_orphan,
                        hook_kind: "work",
                        category: "work_verify",
                        category_label: "已合入待结项",
                        target_id: w.id.clone(),
                        display_name: title_raw.clone(),
                        repo_root: ev_repo_path,
                        is_current: ev_is_current,
                        status_text,
                        work_id_for_cooldown: Some(w.id.clone()),
                        template: TemplateKind::WorkVerify {
                            wid: w.id.clone(),
                            title: title_raw,
                            wait_secs: age_secs,
                            blocked_downstream: Vec::new(),
                            applied: true,
                        },
                    });
                    continue;
                }
            }
        }
        let label = if !wid.is_empty() {
            format!("{wid}:{}", raw_name.replace(['\n', '\r'], " "))
        } else {
            raw_name.replace(['\n', '\r'], " ")
        };
        let dedup_key = format!("{kind}:{rid}:{wid}:{label}");
        if !seen_event_keys.insert(dedup_key) {
            continue;
        }
        let prefix = if is_orphan { "[接盘]" } else { "" };
        let preview = format!("{prefix}{}:{label}", kind_label(kind));
        let target_id = if !rid.is_empty() {
            rid
        } else if !wid.is_empty() {
            wid.to_string()
        } else {
            label.clone()
        };
        out_items.push(PendingItem {
            priority_tier: 4,
            stall_score: 0,
            blocked_downstream: Vec::new(),
            wait_secs,
            is_orphan,
            hook_kind: "events",
            category: "unread_event",
            category_label: "未读事件",
            target_id,
            display_name: label,
            repo_root: ev_repo_path,
            is_current: ev_is_current,
            status_text: preview.clone(),
            work_id_for_cooldown: None,
            template: TemplateKind::UnreadEvent {
                preview,
                cursor_seq: seq.saturating_sub(1),
            },
        });
    }
}

fn agy_stop_guard_path(state: &Path) -> PathBuf {
    state.join("agy-stop-guard.json")
}

fn agy_stop_guard_key(caller_id: &str) -> String {
    let t = caller_id.trim();
    if t.is_empty() {
        "default".to_string()
    } else {
        t.to_string()
    }
}

fn agy_last_user_input_hash(payload: &Value) -> String {
    let raw = s(payload, "lastUserInput").trim();
    if raw.is_empty() {
        return String::new();
    }
    sha1_smol::Sha1::from(raw.as_bytes()).digest().to_string()
}

fn agy_stop_loop_window_secs() -> i64 {
    parse_pos_f64_env(
        "DELEGATE_AGY_STOP_LOOP_WINDOW_SECS",
        DEFAULT_AGY_STOP_LOOP_WINDOW_SECS as f64,
    ) as i64
}

fn agy_stop_guard_clear(state: &Path, caller_id: &str) {
    let path = agy_stop_guard_path(state);
    if !path.is_file() {
        return;
    }
    let mut doc = json(&path);
    let Some(map) = doc.as_object_mut() else {
        return;
    };
    let key = agy_stop_guard_key(caller_id);
    if map.remove(&key).is_some() {
        let _ = write_json(&path, &doc);
    }
}

/// Fallback anti-loop guard for `agy` Stop hooks when `agy` omits `continuationActive: true`
/// and `executionNum > 0` on repeated Stop invocations within the same turn / short window.
/// Returns `true` when the stop should be allowed immediately (and clears the caller's guard
/// entry so the next user turn or reactive wakeup starts fresh).
fn agy_stop_guard_check_and_clear(
    state: &Path,
    caller_id: &str,
    payload: &Value,
    now: i64,
    window_secs: i64,
) -> bool {
    let path = agy_stop_guard_path(state);
    if !path.is_file() {
        return false;
    }
    let mut doc = json(&path);
    let Some(map) = doc.as_object_mut() else {
        return false;
    };
    let key = agy_stop_guard_key(caller_id);
    let Some(rec) = map.get(&key) else {
        return false;
    };
    let blocks = rec["consecutiveBlocks"].as_u64().unwrap_or(0);
    let last_at = rec["lastBlockAt"].as_i64().unwrap_or(0);
    if blocks < DEFAULT_AGY_STOP_MAX_BLOCKS || last_at <= 0 || now < last_at {
        return false;
    }
    let elapsed = now - last_at;
    let cur_hash = agy_last_user_input_hash(payload);
    let prev_hash = s(rec, "lastUserInputHash").trim();
    let same_turn = if !cur_hash.is_empty() && !prev_hash.is_empty() {
        cur_hash == prev_hash && elapsed <= AGY_STOP_SAME_INPUT_WINDOW_SECS
    } else {
        elapsed <= window_secs
    };
    if !same_turn {
        return false;
    }
    map.remove(&key);
    let _ = write_json(&path, &doc);
    true
}

fn agy_stop_guard_record_block(state: &Path, caller_id: &str, payload: &Value, now: i64) {
    let _ = fs::create_dir_all(state);
    let path = agy_stop_guard_path(state);
    let mut doc = json(&path);
    if !doc.is_object() {
        doc = json!({});
    }
    let key = agy_stop_guard_key(caller_id);
    let cutoff = now - 86_400;
    let cur_hash = agy_last_user_input_hash(payload);
    if let Some(map) = doc.as_object_mut() {
        let prev_blocks = map
            .get(&key)
            .filter(|rec| {
                let last_at = rec["lastBlockAt"].as_i64().unwrap_or(0);
                let prev_hash = s(rec, "lastUserInputHash").trim();
                last_at > 0
                    && now >= last_at
                    && (cur_hash.is_empty() || prev_hash.is_empty() || prev_hash == cur_hash)
                    && (now - last_at) <= AGY_STOP_SAME_INPUT_WINDOW_SECS
            })
            .and_then(|rec| rec["consecutiveBlocks"].as_u64())
            .unwrap_or(0);
        map.retain(|k, v| k == &key || v["lastBlockAt"].as_i64().is_some_and(|t| t >= cutoff));
        let mut entry = json!({
            "lastBlockAt": now,
            "consecutiveBlocks": prev_blocks.saturating_add(1),
        });
        if !cur_hash.is_empty() {
            entry["lastUserInputHash"] = json!(cur_hash);
        }
        map.insert(key, entry);
    }
    let _ = write_json(&path, &doc);
}

fn emit_allow(format: HookFormat, guard: Option<&str>) {
    let decision = crate::hosts::StopDecision::Allow {
        guard: guard.map(str::to_string),
        disk_reminder: None,
    };
    if let Some(line) = crate::hosts::render_stop_decision(format, &decision, None) {
        println!("{line}");
    }
}

/// CLI entrypoint for `delegate hook check [--format claude|agy|codex|json] [--cwd PATH]`.
pub fn check_cmd(args: &[String]) -> Res<i32> {
    let mut format = HookFormat::Claude;
    let mut cwd_override: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let (key, inline) = a
            .split_once('=')
            .map_or((a.as_str(), None), |(k, v)| (k, Some(v)));
        match key {
            "--format" => {
                let raw = match inline {
                    Some(v) => v.to_string(),
                    None => {
                        i += 1;
                        args.get(i)
                            .cloned()
                            .ok_or("argument --format: expected claude|agy|codex|json")?
                    }
                };
                format = HookFormat::parse(&raw).ok_or_else(|| {
                    format!("invalid --format '{raw}' (expected: claude, agy, codex, json)")
                })?;
            }
            "--cwd" => {
                let raw = match inline {
                    Some(v) => v.to_string(),
                    None => {
                        i += 1;
                        args.get(i)
                            .cloned()
                            .ok_or("argument --cwd: expected a path")?
                    }
                };
                cwd_override = Some(raw);
            }
            "--json" => format = HookFormat::Json,
            _ => {
                return Err(unrecognized_arg(
                    a,
                    &["--format", "--cwd", "--json"],
                    "delegate hook check [--format claude|agy|codex|json] [--cwd PATH] [--json]",
                ));
            }
        }
        i += 1;
    }

    // Read stdin payload (empty stdin treated as `{}`; malformed non-empty JSON fails open)
    let mut stdin_raw = String::new();
    let _ = io::stdin().read_to_string(&mut stdin_raw);
    let trimmed = stdin_raw.trim();
    let payload: Value = if trimmed.is_empty() {
        json!({})
    } else {
        match serde_json::from_str::<Value>(trimmed) {
            Ok(v) if v.is_object() => v,
            _ => {
                emit_allow(format, Some("invalid_payload"));
                return Ok(0);
            }
        }
    };

    if let Some(guard) = check_entry_guards(&payload, format) {
        if format == HookFormat::Agy && matches!(guard, "loop" | "termination") {
            let (caller_id, _) = resolve_caller(&payload);
            agy_stop_guard_clear(&state_dir(), &caller_id);
        }
        emit_allow(format, Some(guard));
        return Ok(0);
    }

    let cwd = cwd_override
        .or_else(|| {
            let p = s(&payload, "cwd").trim();
            (!p.is_empty()).then(|| p.to_string())
        })
        .unwrap_or_else(|| {
            env::current_dir()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default()
        });

    let state = state_dir();
    let cache = cache_dir();
    let now = epoch() as i64;
    if format == HookFormat::Agy {
        let (caller_id, _) = resolve_caller(&payload);
        if agy_stop_guard_check_and_clear(
            &state,
            &caller_id,
            &payload,
            now,
            agy_stop_loop_window_secs(),
        ) {
            emit_allow(format, Some("loop_fallback"));
            return Ok(0);
        }
    }
    let out = evaluate_core(&state, &cache, &payload, &cwd, now, EvalMode::Check);
    reconcile_auth_remind(&state, &out.active_auth_fail_keys, now);
    if !out.fresh_table_keys.is_empty() {
        let mut table_remind = crate::tables::TableRemindState::load(&state);
        table_remind.reconcile_disappeared_alerts(
            &state,
            &out.fresh_table_keys,
            &out.active_table_alert_keys,
            now,
        );
    }
    let auto_prune = if out.allow_cross_session {
        crate::disk::try_auto_prune_for_stop(&state, &cache, now)
    } else {
        None
    };
    let mut disk_health = crate::disk::inspect_readonly(&state, &cache, now);
    if let Some(crate::disk::AutoPruneOutcome::Pruned { ref report, .. }) = auto_prune {
        if crate::disk::has_fake_space_override() {
            disk_health.apply_prune_report_space(report);
        }
    }
    let disk_note = if out.allow_cross_session {
        disk_health.format_stop_reminder_with_prune(auto_prune.as_ref())
    } else {
        None
    };

    let Some(top) = out.items.first() else {
        if format == HookFormat::Agy {
            agy_stop_guard_clear(&state, &out.caller_id);
        }
        let decision = crate::hosts::StopDecision::Allow {
            guard: None,
            disk_reminder: disk_note,
        };
        let mut extra = json!({
            "diskHealth": disk_health.to_json(),
        });
        if !out.claimed_items.is_empty() {
            extra["claimed"] = json!(out
                .claimed_items
                .iter()
                .map(ClaimedDisplay::to_json)
                .collect::<Vec<_>>());
        }
        if !out.table_warnings.is_empty() {
            extra["tableWarnings"] = json!(out.table_warnings);
        }
        if let Some(line) = crate::hosts::render_stop_decision(format, &decision, Some(&extra)) {
            println!("{line}");
        }
        return Ok(0);
    };

    let remaining = out.items.len().saturating_sub(1);
    let next_cmd = top.next_command(format);
    let mut reason = top.format_block_reason(remaining, format);
    if let Some(ref note) = disk_note {
        reason.push_str(" | ");
        reason.push_str(note);
    }

    // Requirement E: ONLY the single displayed work item is recorded in `work-remind.json`.
    if let Some(ref wid) = top.work_id_for_cooldown {
        let mut remind_map = load_work_remind(&state);
        let caller_key = if out.caller_id.is_empty() {
            "default".to_string()
        } else {
            out.caller_id.clone()
        };
        remind_map
            .entry(wid.clone())
            .or_default()
            .insert(caller_key, now);
        save_work_remind(&state, &remind_map, now);
    }
    if let TemplateKind::TableAlert {
        ref cooldown_key, ..
    } = top.template
    {
        let mut table_remind = crate::tables::TableRemindState::load(&state);
        let caller_key = if out.caller_id.is_empty() {
            "default"
        } else {
            out.caller_id.as_str()
        };
        table_remind.record_reminded(cooldown_key, caller_key, now);
        let _ = table_remind.save(&state, now);
    }
    if let TemplateKind::AuthFailed { ref dedup_key, .. } = top.template {
        let mut remind_map = load_auth_remind(&state);
        let caller_key = if out.caller_id.is_empty() {
            "default".to_string()
        } else {
            out.caller_id.clone()
        };
        remind_map
            .entry(dedup_key.clone())
            .or_default()
            .insert(caller_key, now);
        save_auth_remind(&state, &remind_map, now);
    }

    if format == HookFormat::Agy {
        agy_stop_guard_record_block(&state, &out.caller_id, &payload, now);
    }
    append_stop_log(&state, top.stop_log_record(format), now);

    let decision = crate::hosts::StopDecision::Block {
        reason,
        next_cmd,
        remaining,
        total: out.items.len(),
    };
    let mut extra = json!({
        "item": top.to_json(format),
        "pendingRunCount": out.pending_runs.len(),
        "controllerPendingCount": out.controller_pending_runs.len(),
        "stalePendingCount": out.stale_pending_runs.len(),
        "diskHealth": disk_health.to_json(),
    });
    if !out.table_warnings.is_empty() {
        extra["tableWarnings"] = json!(out.table_warnings);
    }
    if let Some(ref note) = disk_note {
        extra["diskReminder"] = json!(note);
    }
    if let Some(line) = crate::hosts::render_stop_decision(format, &decision, Some(&extra)) {
        println!("{line}");
    }
    Ok(0)
}

/// CLI entrypoint for `delegate hook pending [--json] [--cwd PATH]`.
/// Strictly read-only, zero locks, zero git, zero subprocesses.
pub fn pending_cmd(args: &[String]) -> Res<i32> {
    let mut json_mode = crate::output::json_enabled();
    let mut cwd_override: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let (key, inline) = a
            .split_once('=')
            .map_or((a.as_str(), None), |(k, v)| (k, Some(v)));
        match key {
            "--json" => json_mode = true,
            "--cwd" => {
                let raw = match inline {
                    Some(v) => v.to_string(),
                    None => {
                        i += 1;
                        args.get(i)
                            .cloned()
                            .ok_or("argument --cwd: expected a path")?
                    }
                };
                cwd_override = Some(raw);
            }
            _ => {
                return Err(unrecognized_arg(
                    a,
                    &["--json", "--cwd"],
                    "delegate hook pending [--json] [--cwd PATH]",
                ));
            }
        }
        i += 1;
    }

    let cwd = cwd_override.unwrap_or_else(|| {
        env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    });
    let state = state_dir();
    let cache = cache_dir();
    let now = epoch() as i64;
    let payload = json!({ "cwd": cwd });
    let out = evaluate_core(&state, &cache, &payload, &cwd, now, EvalMode::Pending);
    let disk_health = crate::disk::inspect_readonly(&state, &cache, now);

    if json_mode {
        let items_json: Vec<Value> = out
            .items
            .iter()
            .map(|it| it.to_json(HookFormat::Json))
            .collect();
        let claimed_json: Vec<Value> = out
            .claimed_items
            .iter()
            .map(ClaimedDisplay::to_json)
            .collect();
        let mut doc = json!({
            "total": out.items.len(),
            "pendingRunCount": out.pending_runs.len(),
            "pendingRuns": out.pending_runs,
            "controllerPendingCount": out.controller_pending_runs.len(),
            "controllerPendingRuns": out.controller_pending_runs,
            "stalePendingCount": out.stale_pending_runs.len(),
            "stalePendingRuns": out.stale_pending_runs,
            "claimedCount": claimed_json.len(),
            "claimed": claimed_json,
            "items": items_json,
            "diskHealth": disk_health.to_json(),
        });
        if !out.table_warnings.is_empty() {
            doc["tableWarnings"] = json!(out.table_warnings);
        }
        println!("{doc}");
    } else if out.items.is_empty() {
        println!("当前没有待处理项。");
        for c in &out.claimed_items {
            println!("  [{}] {} · {}（不阻塞，到期自动复提醒）", c.target, c.title, c.label);
        }
        if let Some(note) = disk_health.format_stop_reminder() {
            println!("{note}");
        }
    } else {
        println!("待处理 {} 件（按优先级）：", out.items.len());
        for item in &out.items {
            println!("{}", item.format_pending_line());
        }
        for c in &out.claimed_items {
            println!("  [{}] {} · {}（不阻塞）", c.target, c.title, c.label);
        }
        if let Some(note) = disk_health.format_stop_reminder() {
            println!("{note}");
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_reply_prefixes_handles_multibyte_names() {
        assert_eq!(strip_reply_prefixes("暂缓到期时间测试"), "暂缓到期时间测试");
        assert_eq!(strip_reply_prefixes("reply to reply to 青禾"), "青禾");
        assert_eq!(strip_reply_prefixes("Reply To eta-1"), "eta-1");
    }

    #[test]
    fn shared_pending_classification_fixture_matches_hook_kernel() {
        let fixture_raw = include_str!("../../../tests/fixtures/pending_classification.json");
        let doc: Value = serde_json::from_str(fixture_raw).expect("valid shared fixture json");
        let expected_count = doc["expectedPendingCount"].as_u64().unwrap() as usize;
        let mut expected_pending: Vec<String> = doc["expectedPendingRuns"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        expected_pending.sort();

        let runs: Vec<Value> = doc["runs"].as_array().unwrap().clone();
        let actual_pending = classify_pending_runs(&runs);
        assert_eq!(actual_pending.len(), expected_count);
        assert_eq!(actual_pending, expected_pending);
    }

    #[test]
    fn clip_title_truncates_over_40_chars_with_ellipsis() {
        let exact_40 = "一".repeat(40);
        assert_eq!(clip_title(&exact_40, TITLE_MAX_CHARS), exact_40);

        let over_40 = "一".repeat(45);
        let clipped = clip_title(&over_40, TITLE_MAX_CHARS);
        assert_eq!(clipped, format!("{}…", "一".repeat(40)));
    }

    #[test]
    fn entry_guards_bypass_colleagues_loops_and_non_no_tool_call_termination() {
        let empty = json!({});
        assert_eq!(
            check_entry_guards_with(&empty, HookFormat::Claude, |k| {
                (k == "PI_DELEGATE_ACTIVE").then(|| "1".into())
            }),
            Some("colleague")
        );
        assert_eq!(
            check_entry_guards_with(&empty, HookFormat::Agy, |k| {
                (k == "DELEGATE_AGENT").then(|| "aia".into())
            }),
            Some("colleague")
        );
        assert_eq!(
            check_entry_guards_with(&empty, HookFormat::Agy, |k| {
                (k == "DELEGATE_RUN_DIR").then(|| "/tmp/run".into())
            }),
            Some("colleague")
        );
        assert_eq!(
            check_entry_guards_with(
                &json!({"stop_hook_active": true}),
                HookFormat::Claude,
                |_| { None }
            ),
            Some("loop")
        );
        assert_eq!(
            check_entry_guards_with(
                &json!({"continuationActive": true}),
                HookFormat::Agy,
                |_| None
            ),
            Some("loop")
        );
        assert_eq!(
            check_entry_guards_with(
                &json!({"terminationReason": "USER_CANCELED"}),
                HookFormat::Agy,
                |_| None
            ),
            Some("termination")
        );
        assert_eq!(
            check_entry_guards_with(
                &json!({"terminationReason": "NO_TOOL_CALL"}),
                HookFormat::Agy,
                |_| None
            ),
            None
        );
    }

    #[test]
    fn caller_resolution_priority_matches_spec() {
        let payload = json!({
            "session_id": "claude-payload",
            "conversationId": "agy-payload",
        });
        assert_eq!(
            resolve_caller_with(&payload, |k| match k {
                "DELEGATE_CALLER" => Some("explicit".into()),
                "CLAUDE_CODE_SESSION_ID" => Some("claude-env".into()),
                _ => None,
            }),
            ("explicit".into(), "DELEGATE_CALLER".into())
        );
        assert_eq!(
            resolve_caller_with(&payload, |k| {
                (k == "CLAUDE_CODE_SESSION_ID").then(|| "claude-env".into())
            }),
            ("claude-payload".into(), "CLAUDE_CODE_SESSION_ID".into())
        );
        assert_eq!(
            resolve_caller_with(&json!({"conversationId": "agy-payload"}), |k| {
                (k == "CLAUDE_CODE_SESSION_ID").then(|| "claude-env".into())
            }),
            ("agy-payload".into(), "ANTIGRAVITY_CONVERSATION_ID".into())
        );
        assert_eq!(
            resolve_caller_with(&json!({}), |k| match k {
                "ANTIGRAVITY_AGENT" => Some("1".into()),
                "ANTIGRAVITY_CONVERSATION_ID" => Some("agy-env".into()),
                "CLAUDE_CODE_SESSION_ID" => Some("claude-env".into()),
                _ => None,
            }),
            ("agy-env".into(), "ANTIGRAVITY_CONVERSATION_ID".into())
        );
    }

    #[test]
    fn all_seven_verbatim_templates_and_agy_waiter_match_spec() {
        let make = |template: TemplateKind| PendingItem {
            priority_tier: 1,
            stall_score: 0,
            blocked_downstream: Vec::new(),
            wait_secs: 0,
            is_orphan: false,
            hook_kind: "test",
            category: "test",
            category_label: "测",
            target_id: "x".into(),
            display_name: "x".into(),
            repo_root: None,
            is_current: true,
            status_text: String::new(),
            work_id_for_cooldown: None,
            template,
        };

        let t1 = make(TemplateKind::UnreadDelivery {
            name: "feat-a".into(),
            run: "r1".into(),
        });
        assert_eq!(
            t1.format_block_reason(0, HookFormat::Claude),
            "feat-a 已交付待看。下一步：`delegate card r1`"
        );
        assert_eq!(
            t1.format_block_reason(2, HookFormat::Claude),
            "feat-a 已交付待看。下一步：`delegate card r1`（另有 2 件：`delegate hook pending`）"
        );

        let t2 = make(TemplateKind::Question {
            name: "feat-q".into(),
            run: "r2".into(),
        });
        assert_eq!(
            t2.format_block_reason(1, HookFormat::Claude),
            "feat-q 在等你决定。下一步：`delegate result r2`，再 `delegate reply r2 \"<决定>\"`（另有 1 件：`delegate hook pending`）"
        );

        let t3 = make(TemplateKind::Waiter {
            name: "job-1".into(),
            count: 3,
            any_current: true,
            run_ids: vec!["r3".into()],
            fastest_eta: None,
        });
        assert_eq!(
            t3.format_block_reason(0, HookFormat::Claude),
            "job-1 等 3 个委派在跑，没有挂等待。下一步：后台跑 `delegate wait --any`"
        );
        assert_eq!(
            t3.format_block_reason(0, HookFormat::Agy),
            "job-1 等 3 个委派在跑，没有挂等待。下一步：run_command 设 WaitMsBeforeAsync=500 后台跑 `delegate wait --any`"
        );
        assert_eq!(
            t3.format_block_reason(0, HookFormat::Codex),
            "job-1 等 3 个委派在跑，没有挂等待。下一步：前台分段跑 `delegate wait --any --max 5m`"
        );
        let t3_eta = make(TemplateKind::Waiter {
            name: "job-1".into(),
            count: 3,
            any_current: true,
            run_ids: vec!["r3".into()],
            fastest_eta: Some("02:52 交付".into()),
        });
        assert_eq!(
            t3_eta.format_block_reason(0, HookFormat::Claude),
            "job-1 等 3 个委派在跑，没有挂等待。下一步：后台跑 `delegate wait --any`（最快预计 02:52 交付）"
        );
        assert_eq!(
            t3_eta.format_block_reason(2, HookFormat::Claude),
            "job-1 等 3 个委派在跑，没有挂等待。下一步：后台跑 `delegate wait --any`（最快预计 02:52 交付；另有 2 件：`delegate hook pending`）"
        );

        let t4_plain = make(TemplateKind::Unmerged {
            name: "feat-u".into(),
            run: "r4".into(),
            reason: String::new(),
        });
        assert_eq!(
            t4_plain.format_block_reason(0, HookFormat::Claude),
            "feat-u 已交付未合入。下一步：`delegate card r4`；合不了用 `delegate work defer r4 --until 4h --reason \"…\"`"
        );

        let t4_reason = make(TemplateKind::Unmerged {
            name: "feat-u".into(),
            run: "r4".into(),
            reason: "预合并失败：generate".into(),
        });
        assert_eq!(
            t4_reason.format_block_reason(3, HookFormat::Claude),
            "feat-u 已交付未合入（预合并失败：generate）。下一步：`delegate card r4`；合不了用 `delegate work defer r4 --until 4h --reason \"…\"`（另有 3 件：`delegate hook pending`）"
        );

        let t5 = make(TemplateKind::WorkReady {
            wid: "W012".into(),
            title: "实现增量索引".into(),
            hours: 9,
            brief: "docs/w012.md".into(),
        });
        assert_eq!(
            t5.format_block_reason(0, HookFormat::Claude),
            "[W012] 实现增量索引 就绪 9 小时没派。下一步：`delegate start --work W012 --prompt-file docs/w012.md`"
        );

        let t6 = make(TemplateKind::WorkMissingBrief {
            wid: "W059".into(),
            title: "补测试说明".into(),
        });
        assert_eq!(
            t6.format_block_reason(0, HookFormat::Claude),
            "[W059] 补测试说明 没有任务说明。下一步：`delegate work wait W059 --brief <文件>`（无需派活则 `delegate work close W059 --evidence \"…\"`）"
        );

        let t7 = make(TemplateKind::WorkVerify {
            wid: "W054".into(),
            title: "真机验过".into(),
            wait_secs: 5 * 3600,
            blocked_downstream: Vec::new(),
            applied: false,
        });
        assert_eq!(
            t7.format_block_reason(0, HookFormat::Claude),
            "[W054] 真机验过 待闭环 5 小时。下一步：`delegate work close W054 --evidence \"…\"`"
        );
    }

    #[test]
    fn replied_question_with_result_read_is_not_pending() {
        let runs = vec![
            json!({
                "run": "scout-replied",
                "state": "answered",
                "mode": "read-only",
                "question": true,
                "resultReadAt": "2026-11-27T05:00:00Z",
                "repliedAt": "2026-11-27T05:00:01Z",
            }),
            json!({
                "run": "scout-unreplied",
                "state": "answered",
                "mode": "read-only",
                "question": true,
                "resultReadAt": "2026-11-27T05:00:00Z",
            }),
        ];
        assert_eq!(
            classify_pending_runs(&runs),
            vec!["scout-unreplied".to_string()]
        );
    }

    #[test]
    fn entry_guards_allow_cursor_by_env_or_payload_and_unknown_hosts() {
        let empty = json!({});
        // Cursor via env only
        assert_eq!(
            check_entry_guards_with(&empty, HookFormat::Claude, |k| {
                (k == "CURSOR_VERSION").then(|| "0.50.0".into())
            }),
            Some("unsupported_host")
        );
        assert_eq!(
            check_entry_guards_with(&empty, HookFormat::Claude, |k| {
                (k == "CURSOR_PROJECT_DIR").then(|| "/tmp/p".into())
            }),
            Some("unsupported_host")
        );
        // Cursor via payload only (clean env)
        assert_eq!(
            check_entry_guards_with(
                &json!({"cursor_version": "0.50.0", "cwd": "/tmp/p"}),
                HookFormat::Claude,
                |_| None
            ),
            Some("unsupported_host")
        );
        assert_eq!(
            check_entry_guards_with(
                &json!({"workspace_roots": ["/tmp/p"], "conversation_id": "c-1"}),
                HookFormat::Claude,
                |_| None
            ),
            Some("unsupported_host")
        );
        // Unknown foreign host payload -> allowed
        assert_eq!(
            check_entry_guards_with(
                &json!({"cwd": "/tmp/p", "foreign_tool_version": "1.2"}),
                HookFormat::Claude,
                |_| None
            ),
            Some("unsupported_host")
        );
        // Codex payload resolves caller to CODEX_THREAD_ID and is NOT blocked by entry guard
        let codex_payload = json!({
            "cwd": "/tmp/p",
            "session_id": "01a22178-test",
            "turn_id": "turn-1",
            "stop_hook_active": false,
        });
        assert_eq!(
            check_entry_guards_with(&codex_payload, HookFormat::Codex, |_| None),
            None
        );
        assert_eq!(
            resolve_caller_with(&codex_payload, |_| None),
            ("01a22178-test".into(), "CODEX_THREAD_ID".into())
        );
    }

    #[test]
    fn stranger_session_not_in_sessions_json_does_not_get_cross_session_scope() {
        let mut sessions = serde_json::Map::new();
        sessions.insert(
            "used-in-a".into(),
            json!({ "lastSeenAt": "2026-11-28T09:00:00Z", "repos": ["/repo/a"] }),
        );
        sessions.insert(
            "legacy-in-a".into(),
            json!({ "lastSeenAt": "2026-11-28T09:00:00Z", "cwd": "/repo/a/sub" }),
        );
        sessions.insert(
            "used-in-parent-non-git".into(),
            json!({ "lastSeenAt": "2026-11-28T09:00:00Z", "repos": ["/tmp/parent"] }),
        );
        assert!(!session_used_delegate_in_repo(
            "stranger",
            &sessions,
            "/repo/a",
            "/repo/a",
            &[],
            &[],
        ));
        assert!(session_used_delegate_in_repo(
            "used-in-a",
            &sessions,
            "/repo/a",
            "/repo/a",
            &[],
            &[],
        ));
        assert!(!session_used_delegate_in_repo(
            "used-in-a",
            &sessions,
            "/repo/b",
            "/repo/b",
            &[],
            &[],
        ));
        assert!(session_used_delegate_in_repo(
            "legacy-in-a",
            &sessions,
            "/repo/a",
            "/repo/a",
            &[],
            &[],
        ));
        // Ancestor non-git dir (e.g. $HOME or /tmp/parent) must NOT penetrate child git repos.
        assert!(!session_used_delegate_in_repo(
            "used-in-parent-non-git",
            &sessions,
            "/tmp/parent/repo-b",
            "/tmp/parent/repo-b",
            &[],
            &[],
        ));
        // When outside any git repo, non-git subdir fallback still matches.
        assert!(session_used_delegate_in_repo(
            "used-in-parent-non-git",
            &sessions,
            "",
            "/tmp/parent/sub",
            &[],
            &[],
        ));
    }

    #[test]
    fn owner_drop_blocks_without_gc_worker_upgrades_to_tier2_and_clears_on_ack_or_cursor() {
        let dir = std::env::temp_dir().join(format!(
            "delegate-hook-owner-drop-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let state = dir.join("state");
        let cache = dir.join("cache");
        let repo = dir.join("demo-repo");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(repo.join("tmp")).unwrap();
        write_json(repo.join(".delegate.json"), &json!({"ownerDrop": ["tmp/"]})).unwrap();

        let repo_canon = fs::canonicalize(&repo).unwrap();
        let repo_str = repo_canon.to_string_lossy().into_owned();

        // Write Q01 (deferred) and W001 (blocked on owner:Q01) to work.jsonl
        let q1 = WorkItem {
            id: "Q01".into(),
            title: "建 Acme OAuth App".into(),
            repo: repo_str.clone(),
            state: "deferred".into(),
            defer_until: "2099-01-01T00:00:00Z".into(),
            owner: Some(work::OwnerInfo {
                kind: "act".into(),
                ask: "请把 Acme OAuth 凭据放到交接目录".into(),
                recommendation: "建议完成".into(),
                if_undecided: "阻塞".into(),
                cost: "5m".into(),
                ..Default::default()
            }),
            created_at: "2026-11-28T00:00:00Z".into(),
            updated_at: "2026-11-28T00:00:00Z".into(),
            state_since: "2026-11-28T00:00:00Z".into(),
            ..Default::default()
        };
        let w1 = WorkItem {
            id: "W001".into(),
            title: "接入 Acme OAuth".into(),
            repo: repo_str.clone(),
            state: "blocked".into(),
            wait_on: vec!["owner:Q01".into()],
            created_at: "2026-11-28T00:00:00Z".into(),
            updated_at: "2026-11-28T00:00:00Z".into(),
            state_since: "2026-11-28T00:00:00Z".into(),
            ..Default::default()
        };
        let work_lines = format!("{}\n{}\n", q1.to_json(), w1.to_json());
        fs::write(state.join("work.jsonl"), work_lines).unwrap();

        // Initialize silent baseline (as happens on first write command)
        let mut items = vec![q1.clone(), w1.clone()];
        let _ = crate::owner_drop::sync_locked(&state, &mut items, Some(&repo_canon));

        let now = epoch() as i64;
        let known_caller = "known-controller-session";
        let nongit_caller = "known-nongit-session";
        let non_git_dir = dir.join("non-git-cwd");
        fs::create_dir_all(&non_git_dir).unwrap();
        let non_git_str = non_git_dir.to_string_lossy().into_owned();
        write_json(
            state.join("sessions.json"),
            &json!({
                known_caller: {
                    "lastSeenAt": format_epoch(now, false, "%Y-%m-%dT%H:%M:%SZ"),
                    "repos": [repo_str],
                },
                nongit_caller: {
                    "lastSeenAt": format_epoch(now, false, "%Y-%m-%dT%H:%M:%SZ"),
                    "cwd": non_git_str,
                }
            }),
        )
        .unwrap();
        let payload = json!({"cwd": repo_str, "session_id": known_caller});

        // No new files yet -> hook_check produces 0 items
        let out0 = evaluate_core(&state, &cache, &payload, &repo_str, now, EvalMode::Check);
        assert!(out0.items.is_empty());

        // Drop a 0 B empty file matching Q01 WITHOUT running _gc-worker!
        fs::create_dir_all(repo_canon.join("tmp/secret")).unwrap();
        fs::write(repo_canon.join("tmp/secret/acme-oauth"), "").unwrap();

        let out1 = evaluate_core(&state, &cache, &payload, &repo_str, now, EvalMode::Check);
        assert_eq!(out1.items.len(), 1);
        let top = &out1.items[0];
        assert_eq!(top.priority_tier, 2, "blocking Q01 drop must upgrade to Tier 2");
        assert_eq!(top.blocked_downstream, vec!["W001"]);
        let msg = top.format_block_reason(0, HookFormat::Claude);
        assert!(msg.contains("tmp/secret/acme-oauth"), "got: {msg}");
        assert!(msg.contains("0 B 空文件"), "got: {msg}");
        assert!(msg.contains("可能对应 [Q01]"), "got: {msg}");
        assert!(msg.contains("delegate work close Q01"), "got: {msg}");
        assert!(msg.contains("delegate work ack-drop tmp/secret/acme-oauth"), "got: {msg}");

        // Persist event so `seenSeq > 0`, then verify `events --since` cursor clears it for caller
        let sync_res = crate::owner_drop::sync_locked(&state, &mut items, Some(&repo_canon));
        assert_eq!(sync_res.new_events, 1);
        let seen_state = crate::owner_drop::SeenState::load(&state);
        let seen_seq = seen_state.repos[&repo_str].files["tmp/secret/acme-oauth"].seen_seq;
        assert!(seen_seq > 0);
        write_json(
            state.join("cursors.json"),
            &json!({"callers": {known_caller: {"seq": seen_seq}}}),
        )
        .unwrap();
        let out_read = evaluate_core(&state, &cache, &payload, &repo_str, now, EvalMode::Check);
        assert!(
            out_read.items.is_empty(),
            "cursor past seenSeq must treat drop as read"
        );

        // Reset cursor, then verify stranger session (never used delegate in this repo) is NOT blocked!
        write_json(
            state.join("cursors.json"),
            &json!({"callers": {known_caller: {"seq": 0}}}),
        )
        .unwrap();
        let stranger_payload = json!({
            "cwd": repo_str,
            "session_id": "stranger-session-never-used-delegate",
        });
        let out_stranger =
            evaluate_core(&state, &cache, &stranger_payload, &repo_str, now, EvalMode::Check);
        assert!(
            out_stranger.items.is_empty(),
            "stranger session must not be blocked by OwnerDrop, got: {:?}",
            out_stranger.items
        );

        // Verify running from a non-git directory marks `is_current = false`, adds `【repo】` prefix,
        // and appends `--repo <dir>` to `ack-drop` so the command is executable (both Check & Pending).
        let non_git_payload = json!({"cwd": non_git_str, "session_id": nongit_caller});
        for mode in [EvalMode::Check, EvalMode::Pending] {
            let out_nongit =
                evaluate_core(&state, &cache, &non_git_payload, &non_git_str, now, mode);
            assert_eq!(out_nongit.items.len(), 1);
            let ng_top = &out_nongit.items[0];
            assert!(
                !ng_top.is_current,
                "non-git cwd must not treat repo drop as current"
            );
            let ng_msg = ng_top.format_block_reason(0, HookFormat::Claude);
            assert!(
                ng_msg.contains("【demo-repo】"),
                "missing repo prefix: {ng_msg}"
            );
            assert!(
                ng_msg.contains("--repo "),
                "non-git cwd ack-drop command must include --repo: {ng_msg}"
            );
        }

        // Ack via work close Q01 helper -> clears completely
        let acked = crate::owner_drop::ack_matched_for_work_locked(&state, &q1);
        assert_eq!(acked, 1);
        let out_acked = evaluate_core(&state, &cache, &payload, &repo_str, now, EvalMode::Check);
        assert!(out_acked.items.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stop_hook_suppresses_claimed_items_and_adopted_scouts_until_expiry() {
        let dir = std::env::temp_dir().join(format!(
            "delegate-hook-claim-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let state = dir.join("state");
        let cache = dir.join("cache");
        let repo = dir.join("demo-repo");
        let runs_dir = repo.join(".local/run/delegate");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(&runs_dir).unwrap();
        fs::create_dir_all(repo.join(".git")).unwrap();

        let now = iso_epoch("2026-11-29T05:00:00Z").unwrap();
        let caller = "claude:claim-test-session";
        let repo_str = repo.to_string_lossy().into_owned();

        // 1) Delivered write run (normally nags Stop hook as unmerged), claimed by controller.
        let r1_id = "20261129-120000-claimed-write";
        let r1 = runs_dir.join(r1_id);
        fs::create_dir_all(&r1).unwrap();
        write_json(
            r1.join("meta.json"),
            &json!({
                "run": r1_id,
                "name": "claimed-write",
                "mode": "write",
                "caller": caller,
                "workdir": repo_str,
                "startedAt": "2026-11-29T03:00:00Z",
            }),
        )
        .unwrap();
        write_json(
            r1.join("summary.json"),
            &json!({
                "state": "delivered",
                "finishedAt": "2026-11-29T04:00:00Z",
                "files": ["src/lib.rs"],
                "changes": {"files": 1, "added": 10, "deleted": 0},
            }),
        )
        .unwrap();
        fs::write(r1.join("exit_code"), "0\n").unwrap();

        // 2) Adopted scout run with question:true in summary.json (must NEVER nag Stop hook).
        let rs_id = "20261129-062918-探路-adopted";
        let rs = runs_dir.join(rs_id);
        fs::create_dir_all(&rs).unwrap();
        write_json(
            rs.join("meta.json"),
            &json!({
                "run": rs_id,
                "name": "探路-adopted",
                "mode": "read-only",
                "caller": caller,
                "workdir": repo_str,
                "startedAt": "2026-11-29T02:00:00Z",
                "scoutAdoptedBy": "20261129-062918-writer",
            }),
        )
        .unwrap();
        write_json(
            rs.join("summary.json"),
            &json!({
                "state": "answered",
                "question": true,
                "finishedAt": "2026-11-29T02:10:00Z",
            }),
        )
        .unwrap();
        fs::write(rs.join("exit_code"), "0\n").unwrap();

        // Write work.jsonl with active claim on r1 (until 07:00Z > 05:00Z) and claimed stale verify W002.
        let w1 = json!({
            "id": "W001",
            "title": "claimed-write",
            "repo": repo_str,
            "state": "attention",
            "runs": [r1_id],
            "claimNote": "在工作树跑真机评测",
            "claimAt": "2026-11-29T04:50:00Z",
            "claimUntil": "2026-11-29T07:00:00Z",
            "caller": caller,
            "createdAt": "2026-11-29T03:00:00Z",
            "updatedAt": "2026-11-29T04:50:00Z",
            "stateSince": "2026-11-29T04:00:00Z",
        });
        let w2 = json!({
            "id": "W002",
            "title": "claimed-verify",
            "repo": repo_str,
            "state": "verify",
            "needsVerify": true,
            "claimNote": "人工核对中",
            "claimAt": "2026-11-29T04:40:00Z",
            "claimUntil": "2026-11-29T07:00:00Z",
            "caller": caller,
            "createdAt": "2026-11-28T12:00:00Z",
            "updatedAt": "2026-11-29T04:40:00Z",
            "stateSince": "2026-11-28T12:00:00Z",
        });
        fs::write(state.join("work.jsonl"), format!("{w1}\n{w2}\n")).unwrap();
        write_json(
            state.join("repos.json"),
            &json!([{ "path": repo_str, "runsDir": runs_dir }]),
        )
        .unwrap();

        let payload = json!({"cwd": repo_str, "session_id": caller});
        let out_claimed = evaluate_core(&state, &cache, &payload, &repo_str, now, EvalMode::Check);
        assert!(
            out_claimed.items.is_empty(),
            "Stop hook must not nag on claimed run/work or adopted scout: {:?}",
            out_claimed.items.iter().map(|i| (&i.category, &i.target_id)).collect::<Vec<_>>()
        );
        assert_eq!(out_claimed.claimed_items.len(), 2);
        assert!(out_claimed.claimed_items[0].label.contains("主控处理中：在工作树跑真机评测（已 10 分钟）"));

        // After claim expires (now + 3h), Stop hook immediately reminds again!
        let later = now + 3 * 3600;
        let out_expired = evaluate_core(&state, &cache, &payload, &repo_str, later, EvalMode::Check);
        assert!(
            out_expired.items.iter().any(|i| i.target_id == r1_id),
            "expired claim must re-surface in Stop hook: {:?}",
            out_expired.items.iter().map(|i| (&i.category, &i.target_id)).collect::<Vec<_>>()
        );
        assert!(
            !out_expired.items.iter().any(|i| i.target_id == rs_id),
            "adopted scout must stay silent even later"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn deferred_question_run_is_suppressed_by_stop_hook_until_expiry() {
        let dir = std::env::temp_dir().join(format!(
            "delegate-hook-defer-q-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let state = dir.join("state");
        let cache = dir.join("cache");
        let repo = dir.join("repo");
        let runs_dir = repo.join(".local/run/delegate");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(&runs_dir).unwrap();
        fs::create_dir_all(repo.join(".git")).unwrap();
        let repo_str = repo.to_string_lossy().into_owned();
        let caller = "claude:sess-defer-q-1";
        let now = iso_epoch("2026-11-29T05:00:00Z").unwrap();

        let rq_id = "20261129-132456-cleanup-scout-crates-control-plane";
        let rq = runs_dir.join(rq_id);
        fs::create_dir_all(&rq).unwrap();
        write_json(
            rq.join("meta.json"),
            &json!({
                "run": rq_id,
                "name": "cleanup-scout-crates-control-plane",
                "mode": "read-only",
                "caller": caller,
                "workdir": repo_str,
                "startedAt": "2026-11-29T04:00:00Z",
            }),
        )
        .unwrap();
        write_json(
            rq.join("summary.json"),
            &json!({
                "state": "answered",
                "question": true,
                "finishedAt": "2026-11-29T04:10:00Z",
            }),
        )
        .unwrap();
        fs::write(rq.join("exit_code"), "0\n").unwrap();

        let payload = json!({"cwd": repo_str, "session_id": caller});
        // Baseline without defer: Stop hook MUST report Tier 1 question for rq_id.
        let out_before = evaluate_core(&state, &cache, &payload, &repo_str, now, EvalMode::Check);
        assert!(
            out_before.items.iter().any(|i| i.target_id == rq_id && i.category == "question"),
            "baseline question run must surface in Stop hook: {:?}",
            out_before.items.iter().map(|i| (&i.category, &i.target_id)).collect::<Vec<_>>()
        );

        // Work item W280 defers the question run until 07:00Z (> now 05:00Z).
        let w280 = json!({
            "id": "W280",
            "title": "cleanup-scout-crates-control-plane",
            "repo": repo_str,
            "state": "deferred",
            "runs": [rq_id],
            "deferReason": "误判提问，已记录",
            "deferUntil": "2026-11-29T07:00:00Z",
            "caller": caller,
            "createdAt": "2026-11-29T04:15:00Z",
            "updatedAt": "2026-11-29T04:15:00Z",
            "stateSince": "2026-11-29T04:15:00Z",
        });
        fs::write(state.join("work.jsonl"), format!("{w280}\n")).unwrap();

        let out_deferred = evaluate_core(&state, &cache, &payload, &repo_str, now, EvalMode::Check);
        assert!(
            out_deferred.items.is_empty(),
            "deferred question run must NOT nag Stop hook: {:?}",
            out_deferred.items.iter().map(|i| (&i.category, &i.target_id)).collect::<Vec<_>>()
        );

        // Once defer expires (now + 3h), it re-surfaces in Stop hook.
        let later = now + 3 * 3600;
        let out_expired = evaluate_core(&state, &cache, &payload, &repo_str, later, EvalMode::Check);
        assert!(
            out_expired.items.iter().any(|i| i.target_id == rq_id && i.category == "question"),
            "expired deferred question must re-surface: {:?}",
            out_expired.items.iter().map(|i| (&i.category, &i.target_id)).collect::<Vec<_>>()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn applied_verify_conflict_and_event_cursor_precision() {
        let dir = std::env::temp_dir().join(format!(
            "delegate-hook-w307-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let state = dir.join("state");
        let cache = dir.join("cache");
        let repo = dir.join("repo");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(repo.join(".git")).unwrap();
        let repo_str = repo.to_string_lossy().into_owned();
        let caller = "claude:sess-w307";
        let now = iso_epoch("2026-11-30T10:00:00Z").unwrap();

        // Seed 5 old unrelated events (seq 1..5), a stale `work_ready` for applied W292 (seq 6),
        // and a genuinely ready `work_ready` for W308 (seq 7). Caller cursor stays at 0!
        let mut ev_lines = Vec::new();
        for seq in 1..=5u64 {
            ev_lines.push(
                json!({
                    "seq": seq,
                    "at": "2026-11-29T00:00:00Z",
                    "run": format!("20261129-00000{seq}-old-unrelated"),
                    "repo": repo_str,
                    "kind": "applied",
                    "payload": {"name": "old-unrelated"},
                })
                .to_string(),
            );
        }
        ev_lines.push(
            json!({
                "seq": 6,
                "at": "2026-11-30T04:00:00Z",
                "run": "",
                "repo": repo_str,
                "kind": "work_ready",
                "payload": {"workId": "W292", "name": "已合入待结项工作"},
            })
            .to_string(),
        );
        ev_lines.push(
            json!({
                "seq": 7,
                "at": "2026-11-30T09:55:00Z",
                "run": "",
                "repo": repo_str,
                "kind": "work_ready",
                "payload": {"workId": "W308", "name": "真正就绪工作"},
            })
            .to_string(),
        );
        fs::write(state.join("events.jsonl"), format!("{}\n", ev_lines.join("\n"))).unwrap();
        write_json(
            state.join("cursors.json"),
            &json!({"callers": {caller: {"seq": 0}}}),
        )
        .unwrap();

        let w292 = json!({
            "id": "W292",
            "title": "已合入待结项工作",
            "repo": repo_str,
            "state": "ready",
            "applied": true,
            "cleaned": true,
            "caller": caller,
            "createdAt": "2026-11-30T04:00:00Z",
            "updatedAt": "2026-11-30T04:00:00Z",
            "stateSince": "2026-11-30T04:00:00Z",
        });
        let w308 = json!({
            "id": "W308",
            "title": "真正就绪工作",
            "repo": repo_str,
            "state": "ready",
            "brief": "docs/w308.md",
            "caller": caller,
            "createdAt": "2026-11-30T09:50:00Z",
            "updatedAt": "2026-11-30T09:50:00Z",
            "stateSince": "2026-11-30T09:55:00Z",
        });
        let w305 = json!({
            "id": "W305",
            "title": "冲突待解项",
            "repo": repo_str,
            "state": "attention",
            "runs": ["20261130-090000-w305-run"],
            "applyConflicts": ["shared.txt"],
            "caller": caller,
            "createdAt": "2026-11-30T09:00:00Z",
            "updatedAt": "2026-11-30T09:10:00Z",
            "stateSince": "2026-11-30T09:10:00Z",
        });
        fs::write(
            state.join("work.jsonl"),
            format!("{w292}\n{w308}\n{w305}\n"),
        )
        .unwrap();

        let payload = json!({"cwd": repo_str, "session_id": caller});
        let out = evaluate_core(&state, &cache, &payload, &repo_str, now, EvalMode::Pending);

        // W292's stale `work_ready` event (seq 6) MUST be suppressed; W292 surfaces as `已合入待结项`!
        assert!(
            !out.items.iter().any(|i| i.category == "unread_event" && i.target_id == "W292"),
            "applied W292 must never surface as work_ready unread_event"
        );
        let w292_item = out
            .items
            .iter()
            .find(|i| i.target_id == "W292")
            .expect("aged applied W292 must surface in verify");
        let w292_msg = w292_item.format_block_reason(0, HookFormat::Claude);
        assert!(w292_msg.contains("已合入待结项"), "got: {w292_msg}");
        assert!(
            w292_msg.contains("delegate work close W292 --evidence"),
            "got: {w292_msg}"
        );
        assert!(!w292_msg.contains("delegate start"), "got: {w292_msg}");

        // W308's `work_ready` event (seq 7) MUST point cursor to `seq - 1 = 6`, NOT old `0`!
        let w308_ev = out
            .items
            .iter()
            .find(|i| i.category == "unread_event" && i.target_id == "W308")
            .expect("W308 work_ready event must surface");
        let w308_msg = w308_ev.format_block_reason(0, HookFormat::Claude);
        assert!(
            w308_msg.contains("delegate events --since 6"),
            "cursor must point to seq-1=6, not old cursor 0: {w308_msg}"
        );

        // W305's apply conflict MUST surface with `合入中（有冲突）`, `work close`, and `reply --sync=agent`!
        let w305_item = out
            .items
            .iter()
            .find(|i| i.target_id == "W305" && i.category == "work_apply_conflict")
            .expect("W305 conflict item must surface");
        let w305_msg = w305_item.format_block_reason(0, HookFormat::Claude);
        assert!(w305_msg.contains("合入中（有冲突）"), "got: {w305_msg}");
        assert!(
            w305_msg.contains("delegate work close W305 --evidence"),
            "got: {w305_msg}"
        );
        assert!(
            w305_msg.contains("delegate reply 20261130-090000-w305-run --sync=agent"),
            "got: {w305_msg}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn new_caller_does_not_fallback_to_stale_default_cursor_while_keeping_own_and_recent_events() {
        let dir = std::env::temp_dir().join(format!(
            "delegate-hook-new-caller-cursor-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let state = dir.join("state");
        let cache = dir.join("cache");
        let repo = dir.join("repo");
        let runs_dir = repo.join(".local/run/delegate");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(&runs_dir).unwrap();
        fs::create_dir_all(repo.join(".git")).unwrap();
        let repo_canon = fs::canonicalize(&repo).unwrap();
        let repo_str = repo_canon.to_string_lossy().into_owned();

        let now = iso_epoch("2026-11-30T10:00:00Z").unwrap();
        let week_ago = format_epoch(now - 7 * 86_400, false, "%Y-%m-%dT%H:%M:%SZ");
        let two_min_ago = format_epoch(now - 120, false, "%Y-%m-%dT%H:%M:%SZ");
        let seven_hours_ago = format_epoch(now - 7 * 3600, false, "%Y-%m-%dT%H:%M:%SZ");

        let new_agy = "agy-brand-new-conv";
        let prev_claude = "claude-prev-session";
        let dead_claude = "claude-dead-7h";

        // Build 1200 historical events:
        // - seq 28 (7 days ago): unresolved `work_ready` for W010 (ancient history!)
        // - seq 29..1198 (7 days ago): filler applied events
        // - seq 1199 (2 min ago): fresh `work_ready` for W900
        let mut ev_lines = Vec::new();
        ev_lines.push(
            json!({
                "seq": 28,
                "at": week_ago,
                "run": "",
                "repo": repo_str,
                "kind": "work_ready",
                "payload": {"workId": "W010", "name": "一周前的旧工作项"},
            })
            .to_string(),
        );
        for seq in 29..=1198u64 {
            ev_lines.push(
                json!({
                    "seq": seq,
                    "at": week_ago,
                    "run": format!("20261123-000000-hist-{seq}"),
                    "repo": repo_str,
                    "kind": "applied",
                    "payload": {"name": "hist"},
                })
                .to_string(),
            );
        }
        ev_lines.push(
            json!({
                "seq": 1199,
                "at": two_min_ago,
                "run": "",
                "repo": repo_str,
                "kind": "work_ready",
                "payload": {"workId": "W900", "name": "刚解锁的新工作项"},
            })
            .to_string(),
        );
        fs::write(state.join("events.jsonl"), format!("{}\n", ev_lines.join("\n"))).unwrap();
        fs::write(state.join("events.seq"), "1199\n").unwrap();

        // Work items W010 (ancient ready) and W900 (recent ready)
        let w10 = json!({
            "id": "W010",
            "title": "一周前的旧工作项",
            "repo": repo_str,
            "state": "ready",
            "brief": "docs/w010.md",
            "caller": prev_claude,
            "createdAt": week_ago,
            "updatedAt": week_ago,
            "stateSince": week_ago,
        });
        let w900 = json!({
            "id": "W900",
            "title": "刚解锁的新工作项",
            "repo": repo_str,
            "state": "ready",
            "brief": "docs/w900.md",
            "caller": prev_claude,
            "createdAt": two_min_ago,
            "updatedAt": two_min_ago,
            "stateSince": two_min_ago,
        });
        fs::write(state.join("work.jsonl"), format!("{w10}\n{w900}\n")).unwrap();

        // `default` cursor is stuck at seq=27 from a week ago; `new_agy` is NOT in `callers`.
        write_json(
            state.join("cursors.json"),
            &json!({
                "default": {"seq": 27, "updatedAt": week_ago, "readRuns": {}},
                "callers": {
                    prev_claude: {"seq": 1100, "updatedAt": two_min_ago, "readRuns": {}},
                }
            }),
        )
        .unwrap();
        write_json(
            state.join("sessions.json"),
            &json!({
                new_agy: {"lastSeenAt": two_min_ago, "repos": [repo_str]},
                dead_claude: {"pid": 999999999u64, "lastSeenAt": seven_hours_ago, "repos": [repo_str]},
            }),
        )
        .unwrap();

        // 1) New agy caller MUST NOT surface ancient seq=28 (`--since 27`); only recent W900 (`--since 1198`)!
        let payload = json!({"cwd": repo_str, "conversationId": new_agy});
        let out = evaluate_core(&state, &cache, &payload, &repo_str, now, EvalMode::Check);
        assert!(
            !out.items.iter().any(|i| i.target_id == "W010"),
            "ancient seq=28 must not surface for new caller: {:?}",
            out.items.iter().map(|i| (&i.category, &i.target_id)).collect::<Vec<_>>()
        );
        let w900_ev = out
            .items
            .iter()
            .find(|i| i.category == "unread_event" && i.target_id == "W900")
            .expect("recent W900 event past prev_claude cursor must still surface");
        let msg = w900_ev.format_block_reason(0, HookFormat::Agy);
        assert!(
            msg.contains("delegate events --since 1198"),
            "must suggest recent seq-1=1198, never stale default 27: {msg}"
        );

        // 2) If prev_claude already read up to 1199, new_agy has zero unread alerts!
        write_json(
            state.join("cursors.json"),
            &json!({
                "default": {"seq": 27, "updatedAt": week_ago, "readRuns": {}},
                "callers": {
                    prev_claude: {"seq": 1199, "updatedAt": two_min_ago, "readRuns": {}},
                }
            }),
        )
        .unwrap();
        let out_clean = evaluate_core(&state, &cache, &payload, &repo_str, now, EvalMode::Check);
        assert!(
            !out_clean.items.iter().any(|i| i.category == "unread_event"),
            "already-read non-own alert must not ambush new caller: {:?}",
            out_clean.items.iter().map(|i| (&i.category, &i.target_id)).collect::<Vec<_>>()
        );

        // 3) New agy caller's OWN unread delivery MUST still block even when prev_claude read past its seq!
        let own_rid = "20261130-095900-own-ro";
        let own_dir = runs_dir.join(own_rid);
        fs::create_dir_all(&own_dir).unwrap();
        write_json(
            own_dir.join("meta.json"),
            &json!({
                "run": own_rid,
                "name": "own-ro",
                "mode": "read-only",
                "caller": new_agy,
                "workdir": repo_str,
                "startedAt": two_min_ago,
            }),
        )
        .unwrap();
        write_json(
            own_dir.join("summary.json"),
            &json!({"state": "answered", "finishedAt": two_min_ago}),
        )
        .unwrap();
        fs::write(own_dir.join("exit_code"), "0\n").unwrap();

        // Also add a 7h-old orphan delivery from dead_claude at seq 1201 (within 24h & 500-seq tail).
        let orph_rid = "20261130-030000-orphan-ro";
        let orph_dir = runs_dir.join(orph_rid);
        fs::create_dir_all(&orph_dir).unwrap();
        write_json(
            orph_dir.join("meta.json"),
            &json!({
                "run": orph_rid,
                "name": "orphan-ro",
                "mode": "read-only",
                "caller": dead_claude,
                "workdir": repo_str,
                "startedAt": seven_hours_ago,
            }),
        )
        .unwrap();
        write_json(
            orph_dir.join("summary.json"),
            &json!({"state": "answered", "finishedAt": seven_hours_ago}),
        )
        .unwrap();
        fs::write(orph_dir.join("exit_code"), "0\n").unwrap();

        ev_lines.push(
            json!({
                "seq": 1200,
                "at": two_min_ago,
                "run": own_rid,
                "repo": repo_str,
                "kind": "delivered",
                "payload": {"name": "own-ro", "mode": "read-only", "state": "answered"},
            })
            .to_string(),
        );
        ev_lines.push(
            json!({
                "seq": 1201,
                "at": seven_hours_ago,
                "run": orph_rid,
                "repo": repo_str,
                "kind": "delivered",
                "payload": {"name": "orphan-ro", "mode": "read-only", "state": "answered"},
            })
            .to_string(),
        );
        fs::write(state.join("events.jsonl"), format!("{}\n", ev_lines.join("\n"))).unwrap();
        fs::write(state.join("events.seq"), "1201\n").unwrap();
        write_json(
            state.join("cursors.json"),
            &json!({
                "default": {"seq": 27, "updatedAt": week_ago, "readRuns": {}},
                "callers": {
                    prev_claude: {"seq": 1205, "updatedAt": two_min_ago, "readRuns": {}},
                }
            }),
        )
        .unwrap();

        let out_own = evaluate_core(&state, &cache, &payload, &repo_str, now, EvalMode::Check);
        assert!(
            out_own
                .items
                .iter()
                .any(|i| i.category == "unread_delivery" && i.target_id == own_rid),
            "new caller's own unread delivery must still block: {:?}",
            out_own.items.iter().map(|i| (&i.category, &i.target_id)).collect::<Vec<_>>()
        );
        assert!(
            out_own
                .items
                .iter()
                .any(|i| i.category == "unread_delivery" && i.target_id == orph_rid && i.is_orphan),
            "7h-old orphan delivery must still be taken over: {:?}",
            out_own.items.iter().map(|i| (&i.category, &i.target_id, i.is_orphan)).collect::<Vec<_>>()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn active_reply_child_suppresses_parent_unmerged_across_index_and_repos() {
        let dir = std::env::temp_dir().join(format!(
            "delegate-hook-reply-suppress-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let state = dir.join("state");
        let cache = dir.join("cache");
        let repo_a = dir.join("repo-a");
        let repo_b = dir.join("repo-b");
        let runs_a = repo_a.join(".local/run/delegate");
        let runs_b = repo_b.join(".local/run/delegate");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(&runs_a).unwrap();
        fs::create_dir_all(&runs_b).unwrap();
        fs::create_dir_all(repo_a.join(".git")).unwrap();
        fs::create_dir_all(repo_b.join(".git")).unwrap();

        let repo_a_canon = fs::canonicalize(&repo_a).unwrap();
        let repo_b_canon = fs::canonicalize(&repo_b).unwrap();
        let repo_a_str = repo_a_canon.to_string_lossy().into_owned();
        let repo_b_str = repo_b_canon.to_string_lossy().into_owned();
        let now = iso_epoch("2026-11-30T10:00:00Z").unwrap();
        let caller = "agy-reply-test-conv";
        let live_pid = std::process::id();

        let mk_delivered_parent = |runs_dir: &Path, rid: &str, name: &str, extra_replied: Option<&str>| {
            let rdir = runs_dir.join(rid);
            fs::create_dir_all(&rdir).unwrap();
            let mut m = json!({
                "run": rid,
                "name": name,
                "mode": "write",
                "caller": caller,
                "workdir": repo_a_str,
                "startedAt": "2026-11-30T08:00:00Z",
            });
            if let Some(child_id) = extra_replied {
                m["repliedAt"] = json!("2026-11-30T09:50:00Z");
                m["repliedBy"] = json!(child_id);
            }
            write_json(rdir.join("meta.json"), &m).unwrap();
            write_json(
                rdir.join("summary.json"),
                &json!({
                    "state": "delivered",
                    "finishedAt": "2026-11-30T08:30:00Z",
                    "files": ["src/runner.rs"],
                    "changes": {"files": 1, "added": 20, "deleted": 2},
                }),
            )
            .unwrap();
            fs::write(rdir.join("exit_code"), "0\n").unwrap();
            fs::canonicalize(&rdir).unwrap()
        };

        // Case 1: Same repo — parent delivered, child is active (`starting`) whose stale
        // `index.json` `initial_status` omits `"parent"` (reproduces pre-fix launch.rs bug).
        let p1_id = "20261130-042005-w332-colab-runner";
        let c1_id = "20261130-095000-reply-w332-colab-runner";
        let _p1_dir = mk_delivered_parent(&runs_a, p1_id, "w332-colab-runner", None);
        let c1_dir = runs_a.join(c1_id);
        fs::create_dir_all(&c1_dir).unwrap();
        write_json(
            c1_dir.join("meta.json"),
            &json!({
                "run": c1_id,
                "name": "reply to w332-colab-runner",
                "mode": "write",
                "parent": p1_id,
                "caller": caller,
                "workdir": repo_a_str,
                "startedAt": "2026-11-30T09:50:00Z",
            }),
        )
        .unwrap();
        fs::write(c1_dir.join("pid"), format!("{live_pid}\n")).unwrap();
        let c1_canon = fs::canonicalize(&c1_dir).unwrap();

        // Case 2: Cross-repo — parent in repo_a, active reply child only recorded in index.json under repo_b.
        let p2_id = "20261130-043000-cross-repo-parent";
        let c2_id = "20261130-095100-cross-repo-child";
        let _p2_dir = mk_delivered_parent(&runs_a, p2_id, "cross-repo-parent", None);
        let c2_dir = runs_b.join(c2_id);
        fs::create_dir_all(&c2_dir).unwrap();
        write_json(
            c2_dir.join("meta.json"),
            &json!({
                "run": c2_id,
                "name": "reply to cross-repo-parent",
                "mode": "write",
                "parent": p2_id,
                "caller": caller,
                "workdir": repo_b_str,
                "startedAt": "2026-11-30T09:51:00Z",
            }),
        )
        .unwrap();
        fs::write(c2_dir.join("pid"), format!("{live_pid}\n")).unwrap();
        let c2_canon = fs::canonicalize(&c2_dir).unwrap();

        // Case 3: Parent has `repliedAt` + `repliedBy` for a child not present in scanned repos.
        let p3_id = "20261130-044000-replied-by-only";
        let _p3_dir = mk_delivered_parent(
            &runs_a,
            p3_id,
            "replied-by-only",
            Some("20261130-095200-remote-or-unscanned-child"),
        );

        // Case 4 (control): Unreplied delivered write run MUST still surface as `[未合入]`.
        let p4_id = "20261130-045000-genuinely-unmerged";
        let _p4_dir = mk_delivered_parent(&runs_a, p4_id, "genuinely-unmerged", None);

        // Seed index.json with pre-fix `initial_status` (missing `parent` in status for c1,
        // and `parent` only in `meta` for c2).
        write_json(
            state.join("index.json"),
            &json!({
                "schemaVersion": 2,
                "runs": {
                    c1_canon.to_string_lossy().to_string(): {
                        "repo": repo_a_str,
                        "runsRoot": runs_a.to_string_lossy().to_string(),
                        "status": {
                            "run": c1_id,
                            "name": "reply to w332-colab-runner",
                            "state": "starting",
                            "mode": "write",
                            "dir": c1_canon.to_string_lossy().to_string(),
                        },
                        "meta": {}
                    },
                    c2_canon.to_string_lossy().to_string(): {
                        "repo": repo_b_str,
                        "runsRoot": runs_b.to_string_lossy().to_string(),
                        "status": {
                            "run": c2_id,
                            "name": "reply to cross-repo-parent",
                            "state": "running",
                            "mode": "write",
                            "dir": c2_canon.to_string_lossy().to_string(),
                        },
                        "meta": {
                            "parent": p2_id,
                            "caller": caller,
                        }
                    }
                }
            }),
        )
        .unwrap();

        let payload = json!({"cwd": repo_a_str, "conversationId": caller});
        for mode in [EvalMode::Check, EvalMode::Pending] {
            let out = evaluate_core(&state, &cache, &payload, &repo_a_str, now, mode);
            for suppressed in [p1_id, p2_id, p3_id] {
                assert!(
                    !out.items
                        .iter()
                        .any(|i| i.target_id == suppressed && i.hook_kind == "unmerged"),
                    "mode={mode:?}: replied parent {suppressed} must NOT surface as unmerged: {:?}",
                    out.items.iter().map(|i| (&i.category, &i.target_id)).collect::<Vec<_>>()
                );
                assert!(
                    !out.pending_runs.iter().any(|r| r == suppressed),
                    "mode={mode:?}: replied parent {suppressed} must not be in pending_runs: {:?}",
                    out.pending_runs
                );
            }
            assert!(
                out.items
                    .iter()
                    .any(|i| i.target_id == p4_id && i.hook_kind == "unmerged"),
                "mode={mode:?}: unreplied delivered write run {p4_id} must still surface as unmerged"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn agy_loop_guards_handle_execution_num_and_stateful_fallback_without_blocking_next_turn() {
        // 1) Payload entry guards accept executionNum > 0 (int or protojson string),
        //    execution_num > 0, and continuation_active: true, while executionNum = 0 passes through.
        assert_eq!(
            check_entry_guards_with(
                &json!({"conversationId": "c1", "executionNum": 0, "terminationReason": "NO_TOOL_CALL"}),
                HookFormat::Agy,
                |_| None
            ),
            None
        );
        assert_eq!(
            check_entry_guards_with(
                &json!({"conversationId": "c1", "executionNum": 1, "terminationReason": "NO_TOOL_CALL"}),
                HookFormat::Agy,
                |_| None
            ),
            Some("loop")
        );
        assert_eq!(
            check_entry_guards_with(
                &json!({"conversationId": "c1", "executionNum": "2", "terminationReason": "NO_TOOL_CALL"}),
                HookFormat::Agy,
                |_| None
            ),
            Some("loop")
        );
        assert_eq!(
            check_entry_guards_with(
                &json!({"conversationId": "c1", "execution_num": 1}),
                HookFormat::Agy,
                |_| None
            ),
            Some("loop")
        );
        assert_eq!(
            check_entry_guards_with(
                &json!({"conversationId": "c1", "continuation_active": true}),
                HookFormat::Agy,
                |_| None
            ),
            Some("loop")
        );

        // 2) Stateful fallback guard when agy omits continuationActive & executionNum:
        let dir = std::env::temp_dir().join(format!(
            "delegate-agy-stop-guard-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let state = dir.join("state");
        fs::create_dir_all(&state).unwrap();

        let caller = "agy-conv-loop-test";
        let t0 = 1_800_000_000i64;
        let turn1 = json!({
            "conversationId": caller,
            "lastUserInput": "汇报一下当前状态",
            "terminationReason": "NO_TOOL_CALL"
        });
        let turn2 = json!({
            "conversationId": caller,
            "lastUserInput": "好，接着处理下一项",
            "terminationReason": "NO_TOOL_CALL"
        });
        let no_input = json!({
            "conversationId": caller,
            "terminationReason": "NO_TOOL_CALL"
        });

        // Fresh turn: does not bypass; record 1st block.
        assert!(!agy_stop_guard_check_and_clear(
            &state,
            caller,
            &turn1,
            t0,
            DEFAULT_AGY_STOP_LOOP_WINDOW_SECS
        ));
        agy_stop_guard_record_block(&state, caller, &turn1, t0);

        // Different caller is unaffected.
        assert!(!agy_stop_guard_check_and_clear(
            &state,
            "other-agy-conv",
            &turn1,
            t0 + 5,
            DEFAULT_AGY_STOP_LOOP_WINDOW_SECS
        ));

        // Same turn (same lastUserInput), even 5 minutes later -> fallback allows AND clears guard!
        assert!(agy_stop_guard_check_and_clear(
            &state,
            caller,
            &turn1,
            t0 + 300,
            DEFAULT_AGY_STOP_LOOP_WINDOW_SECS
        ));
        // Next Stop after allow (e.g. reactive wakeup with identical lastUserInput) starts fresh!
        assert!(!agy_stop_guard_check_and_clear(
            &state,
            caller,
            &turn1,
            t0 + 310,
            DEFAULT_AGY_STOP_LOOP_WINDOW_SECS
        ));

        // New user input immediately starts a new turn even 3s after a block (e.g. cancelled prior turn).
        agy_stop_guard_record_block(&state, caller, &turn1, t0 + 400);
        assert!(!agy_stop_guard_check_and_clear(
            &state,
            caller,
            &turn2,
            t0 + 403,
            DEFAULT_AGY_STOP_LOOP_WINDOW_SECS
        ));

        // Without lastUserInput: triggers within short window (180s), expires after window.
        agy_stop_guard_record_block(&state, caller, &no_input, t0 + 500);
        assert!(agy_stop_guard_check_and_clear(
            &state,
            caller,
            &no_input,
            t0 + 510,
            DEFAULT_AGY_STOP_LOOP_WINDOW_SECS
        ));
        agy_stop_guard_record_block(&state, caller, &no_input, t0 + 600);
        assert!(!agy_stop_guard_check_and_clear(
            &state,
            caller,
            &no_input,
            t0 + 600 + DEFAULT_AGY_STOP_LOOP_WINDOW_SECS + 1,
            DEFAULT_AGY_STOP_LOOP_WINDOW_SECS
        ));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn colab_idle_hook_blocks_with_top_priority_and_skips_when_unconfigured_or_healthy() {
        let dir = env::temp_dir().join(format!(
            "delegate-hook-colab-test-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let state = dir.join("state");
        let cache = dir.join("cache");
        let cwd_dir = dir.join("repo");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(&cwd_dir).unwrap();

        let now = iso_epoch("2026-11-30T06:30:00Z").unwrap();
        let payload = json!({ "session_id": "ctrl-colab-test", "cwd": cwd_dir.to_string_lossy() });
        let cwd_str = cwd_dir.to_string_lossy().into_owned();

        // 1. Missing colab-status.json => silently skipped (zero items, zero subprocess).
        let out_missing = evaluate_core(&state, &cache, &payload, &cwd_str, now, EvalMode::Pending);
        assert!(out_missing.items.is_empty());

        // 2. Healthy active Colab training (current process PID is alive, log updated 1m ago) => no block.
        let status_file = cache.join(crate::colab::STATUS_FILE_NAME);
        let healthy = json!({
            "updatedAt": "2026-11-30T06:29:30Z",
            "balance": 90.0,
            "usageRate": 1.96,
            "activeAssignments": 1,
            "sessions": [{
                "name": "train-a100",
                "endpoint": "m-s-live",
                "gpu": "A100",
                "localPid": std::process::id(),
                "runName": "exp-1",
                "step": 100,
                "lastLogAt": "2026-11-30T06:29:00Z"
            }]
        });
        write_json(&status_file, &healthy).unwrap();
        let out_healthy = evaluate_core(&state, &cache, &payload, &cwd_str, now, EvalMode::Check);
        assert!(out_healthy.items.is_empty());

        // 3. Stale log (> 5m) => high-priority tier 0 block & pending line matches exact spec.
        let stale = json!({
            "updatedAt": "2026-11-30T06:29:30Z",
            "balance": 88.5,
            "usageRate": 1.96,
            "activeAssignments": 1,
            "sessions": [{
                "name": "train-a100",
                "endpoint": "m-s-live",
                "gpu": "A100",
                "localPid": std::process::id(),
                "lastLogAt": "2026-11-30T06:22:00Z"
            }]
        });
        write_json(&status_file, &stale).unwrap();
        let out_stale = evaluate_core(&state, &cache, &payload, &cwd_str, now, EvalMode::Pending);
        assert_eq!(out_stale.items.len(), 1);
        let item = &out_stale.items[0];
        assert_eq!(item.priority_tier, 0);
        assert_eq!(item.hook_kind, "colab_idle");
        assert_eq!(item.category, "colab_idle");
        assert_eq!(
            item.format_pending_line(),
            "[Colab 空转] A100 空转 8m (1.96 CU/h) · 下一步：delegate colab stop train-a100"
        );
        let block_reason = item.format_block_reason(0, HookFormat::Claude);
        assert!(
            block_reason.contains("[Colab 空转] A100 空转 8m (1.96 CU/h)"),
            "reason={block_reason}"
        );
        assert!(
            block_reason.contains("delegate colab stop train-a100"),
            "reason={block_reason}"
        );

        // 4. Orphan assignment (> 2m, empty sessions) => next command degrades to `delegate colab stop`.
        let orphan = json!({
            "updatedAt": "2026-11-30T06:29:30Z",
            "orphanSinceAt": "2026-11-30T06:24:00Z",
            "balance": 50.0,
            "usageRate": 1.96,
            "activeAssignments": 1,
            "sessions": []
        });
        write_json(&status_file, &orphan).unwrap();
        let out_orphan = evaluate_core(&state, &cache, &payload, &cwd_str, now, EvalMode::Check);
        assert_eq!(out_orphan.items.len(), 1);
        assert_eq!(
            out_orphan.items[0].format_pending_line(),
            "[Colab 空转] Colab GPU 空转 6m (1.96 CU/h) · 下一步：delegate colab stop"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stop_hook_check_isolates_cross_repo_non_blocking_work_while_preserving_pending_own_same_repo_and_tier2() {
        let dir = env::temp_dir().join(format!(
            "delegate-hook-cross-repo-isolation-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let state = dir.join("state");
        let cache = dir.join("cache");
        let repo_cur = dir.join("pi-rust");
        let repo_other = dir.join("norvane");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(repo_cur.join(".git")).unwrap();
        fs::create_dir_all(repo_other.join(".git")).unwrap();
        let cur_str = fs::canonicalize(&repo_cur)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let other_str = fs::canonicalize(&repo_other)
            .unwrap()
            .to_string_lossy()
            .into_owned();

        let now = iso_epoch("2026-11-30T12:00:00Z").unwrap();
        let two_min_ago = format_epoch(now - 120, false, "%Y-%m-%dT%H:%M:%SZ");
        let two_days_ago = format_epoch(now - 48 * 3600, false, "%Y-%m-%dT%H:%M:%SZ");
        let one_hour_ago = format_epoch(now - 3600, false, "%Y-%m-%dT%H:%M:%SZ");

        let ctrl_cur = "agy:sess-pi-rust";
        let ctrl_other = "agy:sess-norvane";
        let ctrl_dead = "agy:sess-dead";

        // Current caller has used delegate in `repo_cur` so `allow_cross_session == true`.
        write_json(
            state.join("sessions.json"),
            &json!({
                ctrl_cur: {"lastSeenAt": two_min_ago, "repos": [cur_str]},
                ctrl_dead: {"pid": 999999999u64, "lastSeenAt": two_days_ago, "repos": [other_str]},
            }),
        )
        .unwrap();
        write_json(
            state.join("cursors.json"),
            &json!({
                "callers": {
                    ctrl_cur: {"seq": 1, "updatedAt": two_min_ago, "readRuns": {}},
                }
            }),
        )
        .unwrap();

        // Cross-repo non-blocking items in `norvane` owned by other/dead callers:
        // - W346: unread `work_ready` event (other caller)
        // - W347: stale ordinary `ready` item (dead caller, 48h old)
        // - W348: non-blocking aged `verify` item (dead caller, 48h old)
        // - W349: non-blocking `apply_conflict` item (dead caller)
        let ev_w346 = json!({
            "seq": 2,
            "at": two_min_ago,
            "run": "",
            "repo": other_str,
            "kind": "work_ready",
            "payload": {"workId": "W346", "name": "norvane 就绪项"},
        });
        fs::write(state.join("events.jsonl"), format!("{ev_w346}\n")).unwrap();
        fs::write(state.join("events.seq"), "2\n").unwrap();

        let w346 = json!({
            "id": "W346",
            "title": "norvane 就绪项",
            "repo": other_str,
            "state": "ready",
            "brief": "docs/w346.md",
            "caller": ctrl_other,
            "createdAt": two_min_ago,
            "updatedAt": two_min_ago,
            "stateSince": two_min_ago,
        });
        let w347 = json!({
            "id": "W347",
            "title": "norvane 陈旧就绪项",
            "repo": other_str,
            "state": "ready",
            "brief": "docs/w347.md",
            "caller": ctrl_dead,
            "createdAt": two_days_ago,
            "updatedAt": two_days_ago,
            "stateSince": two_days_ago,
        });
        let w348 = json!({
            "id": "W348",
            "title": "norvane 非阻塞待闭环",
            "repo": other_str,
            "state": "verify",
            "caller": ctrl_dead,
            "createdAt": two_days_ago,
            "updatedAt": two_days_ago,
            "stateSince": two_days_ago,
        });
        let w349 = json!({
            "id": "W349",
            "title": "norvane 非阻塞冲突",
            "repo": other_str,
            "state": "attention",
            "applyConflicts": ["lib.rs"],
            "caller": ctrl_dead,
            "createdAt": two_days_ago,
            "updatedAt": two_days_ago,
            "stateSince": two_days_ago,
        });
        fs::write(
            state.join("work.jsonl"),
            format!("{w346}\n{w347}\n{w348}\n{w349}\n"),
        )
        .unwrap();

        let payload = json!({"cwd": cur_str, "session_id": ctrl_cur});

        // 1. In EvalMode::Check (Stop hook), none of the other repo's non-blocking items block `pi-rust`.
        let out_check = evaluate_core(&state, &cache, &payload, &cur_str, now, EvalMode::Check);
        assert!(
            out_check.items.is_empty(),
            "EvalMode::Check must not block on cross-repo non-blocking items, got: {:?}",
            out_check
                .items
                .iter()
                .map(|i| (&i.category, &i.target_id))
                .collect::<Vec<_>>()
        );

        // 2. In EvalMode::Pending (global view), all cross-repo items remain visible.
        let out_pending = evaluate_core(&state, &cache, &payload, &cur_str, now, EvalMode::Pending);
        assert!(
            out_pending
                .items
                .iter()
                .any(|i| i.category == "unread_event" && i.target_id == "W346"),
            "EvalMode::Pending must keep cross-repo work_ready event visible"
        );
        assert!(
            out_pending
                .items
                .iter()
                .any(|i| i.category == "work_ready" && i.target_id == "W347"),
            "EvalMode::Pending must keep cross-repo ready work item visible"
        );
        assert!(
            out_pending
                .items
                .iter()
                .any(|i| i.category == "work_verify" && i.target_id == "W348"),
            "EvalMode::Pending must keep cross-repo non-blocking verify visible"
        );
        assert!(
            out_pending
                .items
                .iter()
                .any(|i| i.category == "work_apply_conflict" && i.target_id == "W349"),
            "EvalMode::Pending must keep cross-repo non-blocking apply_conflict visible"
        );

        // 3. Add:
        //    - W351: cross-repo `work_ready` created by `ctrl_cur` itself (must still surface in Check)
        //    - W352: same-repo `work_ready` created by `ctrl_other` (must still surface in Check)
        //    - W353 -> W354: cross-repo Tier 2 blocking `verify` (must penetrate in Check)
        let ev_w351 = json!({
            "seq": 3,
            "at": two_min_ago,
            "run": "",
            "repo": other_str,
            "kind": "work_ready",
            "payload": {"workId": "W351", "name": "本会话建的跨仓项"},
        });
        let ev_w352 = json!({
            "seq": 4,
            "at": two_min_ago,
            "run": "",
            "repo": cur_str,
            "kind": "work_ready",
            "payload": {"workId": "W352", "name": "同仓另一会话就绪项"},
        });
        fs::write(
            state.join("events.jsonl"),
            format!("{ev_w346}\n{ev_w351}\n{ev_w352}\n"),
        )
        .unwrap();
        fs::write(state.join("events.seq"), "4\n").unwrap();

        let w351 = json!({
            "id": "W351",
            "title": "本会话建的跨仓项",
            "repo": other_str,
            "state": "ready",
            "brief": "docs/w351.md",
            "caller": ctrl_cur,
            "createdAt": two_min_ago,
            "updatedAt": two_min_ago,
            "stateSince": two_min_ago,
        });
        let w352 = json!({
            "id": "W352",
            "title": "同仓另一会话就绪项",
            "repo": cur_str,
            "state": "ready",
            "brief": "docs/w352.md",
            "caller": ctrl_other,
            "createdAt": two_min_ago,
            "updatedAt": two_min_ago,
            "stateSince": two_min_ago,
        });
        let w353 = json!({
            "id": "W353",
            "title": "norvane 卡链阻塞项",
            "repo": other_str,
            "state": "verify",
            "caller": ctrl_dead,
            "createdAt": one_hour_ago,
            "updatedAt": one_hour_ago,
            "stateSince": one_hour_ago,
        });
        let w354 = json!({
            "id": "W354",
            "title": "norvane 下游被挡项",
            "repo": other_str,
            "state": "waiting",
            "waitOn": ["work_applied:W353"],
            "caller": ctrl_dead,
            "createdAt": one_hour_ago,
            "updatedAt": one_hour_ago,
            "stateSince": one_hour_ago,
        });
        fs::write(
            state.join("work.jsonl"),
            format!("{w346}\n{w347}\n{w348}\n{w349}\n{w351}\n{w352}\n{w353}\n{w354}\n"),
        )
        .unwrap();

        let out_check2 = evaluate_core(&state, &cache, &payload, &cur_str, now, EvalMode::Check);
        assert!(
            !out_check2.items.iter().any(|i| i.target_id == "W346"),
            "cross-repo other-caller W346 must stay filtered in Check"
        );
        assert!(
            !out_check2.items.iter().any(|i| i.target_id == "W347"),
            "cross-repo non-blocking ready W347 must stay filtered in Check"
        );
        assert!(
            out_check2
                .items
                .iter()
                .any(|i| i.category == "unread_event" && i.target_id == "W351"),
            "caller's own cross-repo work_ready W351 must still surface in Check"
        );
        assert!(
            out_check2
                .items
                .iter()
                .any(|i| i.category == "unread_event" && i.target_id == "W352"),
            "same-repo other-caller work_ready W352 must still surface in Check"
        );
        assert!(
            out_check2
                .items
                .iter()
                .any(|i| i.category == "stall_verify" && i.priority_tier == 2 && i.target_id == "W353"),
            "cross-repo Tier 2 blocking stall_verify W353 must still penetrate in Check"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stop_hook_table_alerts_priority_isolation_stale_claim_snooze_and_cooldown() {
        let dir = env::temp_dir().join(format!(
            "delegate-hook-tables-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let state = dir.join("state");
        let cache = dir.join("cache");
        let repo_cur = dir.join("norvane");
        let repo_other = dir.join("other-repo");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(repo_cur.join(".git")).unwrap();
        fs::create_dir_all(repo_cur.join(".local/run")).unwrap();
        fs::create_dir_all(repo_other.join(".git")).unwrap();
        fs::create_dir_all(repo_other.join(".local/run")).unwrap();

        let cur_str = fs::canonicalize(&repo_cur)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let other_str = fs::canonicalize(&repo_other)
            .unwrap()
            .to_string_lossy()
            .into_owned();

        let now = iso_epoch("2026-12-01T20:20:00Z").unwrap();
        let fresh_ts = format_epoch(now - 120, false, "%Y-%m-%dT%H:%M:%SZ");
        let stale_ts = format_epoch(now - 3600, false, "%Y-%m-%dT%H:%M:%SZ");

        let ctrl_cur = "agy:sess-norvane";
        let ctrl_unused = "agy:sess-never-used-delegate";
        let ctrl_other = "agy:sess-other";

        write_json(
            state.join("sessions.json"),
            &json!({
                ctrl_cur: {"lastSeenAt": fresh_ts, "repos": [cur_str]},
            }),
        )
        .unwrap();
        write_json(state.join("repos.json"), &json!([cur_str, other_str])).unwrap();

        // Configure repo_cur with 3 tables: high, normal (caps high->normal), off, and broken
        write_json(
            repo_cur.join(".delegate.json"),
            &json!({
                "tables": [
                    {
                        "id": "gpu-queue",
                        "title": "GPU 训练队列",
                        "snapshotPath": ".local/run/gpu.json",
                        "hook": "high"
                    },
                    {
                        "id": "capped-table",
                        "title": "普通表",
                        "snapshotPath": ".local/run/capped.json"
                    },
                    {
                        "id": "muted-table",
                        "title": "静默表",
                        "snapshotPath": ".local/run/muted.json",
                        "hook": "off"
                    },
                    {
                        "id": "broken-table",
                        "title": "坏表",
                        "snapshotPath": ".local/run/broken.json",
                        "hook": "high"
                    }
                ]
            }),
        )
        .unwrap();

        // Configure repo_other with a high table
        write_json(
            repo_other.join(".delegate.json"),
            &json!({
                "tables": [
                    {
                        "id": "other-queue",
                        "title": "他仓队列",
                        "snapshotPath": ".local/run/other.json",
                        "hook": "high"
                    }
                ]
            }),
        )
        .unwrap();

        // Snapshots
        write_json(
            repo_cur.join(".local/run/gpu.json"),
            &json!({
                "version": 1,
                "updatedAt": fresh_ts,
                "staleAfterSeconds": 900,
                "summary": "8.18 空卡",
                "alerts": [{
                    "id": "8.18-idle-p0",
                    "severity": "high",
                    "message": "8.18 RTX 5090 空闲，P0 就绪",
                    "next": "uv run python scripts/train_queue.py dispatch --next",
                    "workId": "W416",
                    "detailPath": ".local/run/qwen3.yaml",
                    "cooldownSeconds": 1800
                }]
            }),
        )
        .unwrap();
        write_json(
            repo_cur.join(".local/run/capped.json"),
            &json!({
                "version": 1,
                "updatedAt": fresh_ts,
                "summary": "低优",
                "alerts": [{
                    "id": "norm-1",
                    "severity": "high",
                    "message": "默认 hook=normal 应降为 normal",
                    "next": "echo ok"
                }]
            }),
        )
        .unwrap();
        write_json(
            repo_cur.join(".local/run/muted.json"),
            &json!({
                "version": 1,
                "updatedAt": fresh_ts,
                "summary": "关",
                "alerts": [{
                    "id": "off-1",
                    "severity": "high",
                    "message": "hook=off 永不拦截",
                    "next": "echo ok"
                }]
            }),
        )
        .unwrap();
        fs::write(repo_cur.join(".local/run/broken.json"), "not-json").unwrap();

        write_json(
            repo_other.join(".local/run/other.json"),
            &json!({
                "version": 1,
                "updatedAt": fresh_ts,
                "summary": "他仓",
                "alerts": [
                    {
                        "id": "other-unowned",
                        "severity": "high",
                        "message": "他仓无主高优",
                        "next": "echo other"
                    },
                    {
                        "id": "other-owned",
                        "severity": "high",
                        "message": "绑定本会话 workId 的跨仓高优",
                        "next": "echo owned",
                        "workId": "W500"
                    }
                ]
            }),
        )
        .unwrap();

        // Work items: W416 (unclaimed initially), W500 (owned by ctrl_cur in other_repo),
        // plus an unread event in repo_cur (Tier 4) so we can verify Tier 3 beats Tier 4!
        let w416 = json!({
            "id": "W416",
            "title": "训练队列母卡",
            "repo": cur_str,
            "state": "active",
            "caller": ctrl_cur,
            "createdAt": fresh_ts,
            "updatedAt": fresh_ts,
            "stateSince": fresh_ts
        });
        let w500 = json!({
            "id": "W500",
            "title": "本会话他仓卡",
            "repo": other_str,
            "state": "active",
            "caller": ctrl_cur,
            "createdAt": fresh_ts,
            "updatedAt": fresh_ts,
            "stateSince": fresh_ts
        });
        let w501 = json!({
            "id": "W501",
            "title": "他会话卡",
            "repo": other_str,
            "state": "active",
            "caller": ctrl_other,
            "createdAt": fresh_ts,
            "updatedAt": fresh_ts,
            "stateSince": fresh_ts
        });
        fs::write(state.join("work.jsonl"), format!("{w416}\n{w500}\n{w501}\n")).unwrap();

        // Add an unread alert event (Tier 4) in cur_repo
        let ev = json!({
            "seq": 2,
            "at": fresh_ts,
            "run": "",
            "repo": cur_str,
            "kind": "work_ready",
            "payload": {"workId": "W416", "name": "unread-tier4"}
        });
        fs::write(state.join("events.jsonl"), format!("{ev}\n")).unwrap();
        fs::write(state.join("events.seq"), "2\n").unwrap();
        write_json(
            state.join("cursors.json"),
            &json!({"callers": {ctrl_cur: {"seq": 1, "updatedAt": fresh_ts, "readRuns": {}}}}),
        )
        .unwrap();

        // 1. Unused delegate session -> silently allowed (zero table items!)
        let unused_payload = json!({"cwd": cur_str, "session_id": ctrl_unused});
        let out_unused = evaluate_core(
            &state,
            &cache,
            &unused_payload,
            &cur_str,
            now,
            EvalMode::Check,
        );
        assert!(
            !out_unused.items.iter().any(|i| i.hook_kind == "table"),
            "unused session must not be blocked by table alerts"
        );

        // 2. Active delegate session in cur_repo:
        //    - broken-table recorded in table_warnings (no crash)
        //    - muted-table (hook=off) absent
        //    - other-unowned isolated out in EvalMode::Check, while other-owned (bound to ctrl_cur) surfaces
        //    - Tier 3 table_high beats Tier 4 unread_event, which beats Tier 8 table_normal (capped-table)
        let cur_payload = json!({"cwd": cur_str, "session_id": ctrl_cur});
        let out_cur = evaluate_core(&state, &cache, &cur_payload, &cur_str, now, EvalMode::Check);
        assert_eq!(out_cur.table_warnings.len(), 1);
        assert_eq!(out_cur.table_warnings[0]["id"], "broken-table");
        assert!(!out_cur.items.iter().any(|i| i.target_id.contains("muted-table")));
        assert!(!out_cur.items.iter().any(|i| i.target_id.contains("other-unowned")));
        assert!(out_cur.items.iter().any(|i| i.target_id == "table:other-queue:other-owned"));

        let top = &out_cur.items[0];
        assert_eq!(top.priority_tier, 3);
        assert_eq!(top.category, "table_high");
        assert_eq!(top.hook_kind, "table");
        assert_eq!(top.target_id, "table:gpu-queue:8.18-idle-p0");
        let reason = top.format_block_reason(1, HookFormat::Claude);
        assert!(reason.contains("GPU 训练队列"), "{reason}");
        assert!(reason.contains("原文：.local/run/qwen3.yaml"), "{reason}");
        assert!(reason.contains("delegate table snooze gpu-queue:8.18-idle-p0"), "{reason}");

        let rec = top.stop_log_record(HookFormat::Claude);
        assert_eq!(rec["hook"], "table");
        assert_eq!(rec["tableId"], "gpu-queue");
        assert_eq!(rec["alertId"], "8.18-idle-p0");
        assert_eq!(rec["workIds"], json!(["W416"]));

        // Verify unread_event is Tier 4 and capped-table is Tier 8 (capped from high -> normal)
        let unread = out_cur
            .items
            .iter()
            .find(|i| i.category == "unread_event")
            .expect("unread event present");
        assert_eq!(unread.priority_tier, 4);
        let capped = out_cur
            .items
            .iter()
            .find(|i| i.target_id == "table:capped-table:norm-1")
            .expect("capped table present");
        assert_eq!(capped.priority_tier, 8);
        assert_eq!(capped.category, "table_normal");

        // 3. In EvalMode::Pending, cross-repo unowned alert IS visible
        let out_pending = evaluate_core(&state, &cache, &cur_payload, &cur_str, now, EvalMode::Pending);
        assert!(out_pending
            .items
            .iter()
            .any(|i| i.target_id == "table:other-queue:other-unowned"));

        // 4. Stale snapshot suppresses alerts in BOTH Check and Pending
        write_json(
            repo_cur.join(".local/run/gpu.json"),
            &json!({
                "version": 1,
                "updatedAt": stale_ts,
                "staleAfterSeconds": 900,
                "summary": "旧数据",
                "alerts": [{
                    "id": "8.18-idle-p0",
                    "severity": "high",
                    "message": "过期告警",
                    "next": "echo stale"
                }]
            }),
        )
        .unwrap();
        let out_stale = evaluate_core(&state, &cache, &cur_payload, &cur_str, now, EvalMode::Check);
        assert!(!out_stale
            .items
            .iter()
            .any(|i| i.target_id == "table:gpu-queue:8.18-idle-p0"));

        // 5. Restore fresh snapshot, then claim W416 -> alert automatically exempted!
        write_json(
            repo_cur.join(".local/run/gpu.json"),
            &json!({
                "version": 1,
                "updatedAt": fresh_ts,
                "staleAfterSeconds": 900,
                "summary": "空卡",
                "alerts": [{
                    "id": "8.18-idle-p0",
                    "severity": "high",
                    "message": "8.18 空卡",
                    "next": "echo dispatch",
                    "workId": "W416"
                }]
            }),
        )
        .unwrap();
        let w416_claimed = json!({
            "id": "W416",
            "title": "训练队列母卡",
            "repo": cur_str,
            "state": "active",
            "caller": ctrl_cur,
            "claimNote": "手动排障中",
            "claimAt": fresh_ts,
            "claimUntil": format_epoch(now + 3600, false, "%Y-%m-%dT%H:%M:%SZ"),
            "createdAt": fresh_ts,
            "updatedAt": fresh_ts,
            "stateSince": fresh_ts
        });
        fs::write(state.join("work.jsonl"), format!("{w416_claimed}\n{w500}\n")).unwrap();
        let out_claimed = evaluate_core(&state, &cache, &cur_payload, &cur_str, now, EvalMode::Check);
        assert!(!out_claimed
            .items
            .iter()
            .any(|i| i.target_id == "table:gpu-queue:8.18-idle-p0"));

        // 6. Cooldown skips in EvalMode::Check but remains visible in EvalMode::Pending
        fs::write(state.join("work.jsonl"), format!("{w416}\n{w500}\n")).unwrap();
        let mut tr = crate::tables::TableRemindState::default();
        tr.record_reminded(
            &crate::tables::alert_key(&cur_str, "gpu-queue", "8.18-idle-p0"),
            ctrl_cur,
            now - 60,
        );
        tr.save(&state, now).unwrap();
        let out_cd = evaluate_core(&state, &cache, &cur_payload, &cur_str, now, EvalMode::Check);
        assert!(!out_cd
            .items
            .iter()
            .any(|i| i.target_id == "table:gpu-queue:8.18-idle-p0"));
        let out_cd_pending =
            evaluate_core(&state, &cache, &cur_payload, &cur_str, now, EvalMode::Pending);
        assert!(out_cd_pending
            .items
            .iter()
            .any(|i| i.target_id == "table:gpu-queue:8.18-idle-p0"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn auth_failed_hook_reports_once_with_dedup_and_clears_after_relogin() {
        let dir = std::env::temp_dir().join(format!(
            "delegate-hook-auth-fail-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let state = dir.join("state");
        let cache = dir.join("cache");
        let repo = dir.join("repo");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(repo.join(".git")).unwrap();

        let now = 1_770_030_000i64;
        let auth_ep = now - 120;
        write_json(
            state.join("agy-quota.json"),
            &json!({
                "schemaVersion": 1,
                "accounts": {
                    "primary": {
                        "fetchedEpoch": now - 60,
                        "ok": true,
                        "entries": []
                    },
                    "guimondbuchinsky": {
                        "fetchedAt": "",
                        "fetchedEpoch": 0,
                        "ok": false,
                        "authFailedEpoch": auth_ep,
                        "authFailedAt": format_epoch(auth_ep, false, "%Y-%m-%dT%H:%M:%SZ"),
                        "lastError": "HTTP 401 Unauthorized: invalid_grant"
                    }
                }
            }),
        )
        .unwrap();
        write_json(
            cache.join("colab-status.json"),
            &json!({
                "schemaVersion": 1,
                "account": "colab-main",
                "accounts": [
                    {
                        "id": "colab-main",
                        "active": true,
                        "balance": 50.0,
                        "usageRate": 0.0,
                        "activeAssignments": 0,
                        "authFailedEpoch": auth_ep + 10,
                        "authFailedAt": format_epoch(auth_ep + 10, false, "%Y-%m-%dT%H:%M:%SZ"),
                        "lastError": "401 unauthorized"
                    }
                ],
                "sessions": []
            }),
        )
        .unwrap();

        let cwd = repo.to_string_lossy().to_string();
        let payload = json!({
            "cwd": cwd,
            "session_id": "ctrl-auth-1"
        });

        // 1. Both agy backup and Colab auth failures appear in EvalMode::Check and EvalMode::Pending.
        let out1 = evaluate_core(&state, &cache, &payload, &cwd, now, EvalMode::Check);
        let agy_item = out1
            .items
            .iter()
            .find(|i| i.target_id == "agy:guimondbuchinsky")
            .expect("agy auth_failed item expected");
        assert_eq!(agy_item.category, "auth_failed");
        let agy_reason = agy_item.format_block_reason(0, HookFormat::Claude);
        assert!(
            agy_reason.contains("guimondbuchinsky")
                && agy_reason.contains("delegate agy login guimondbuchinsky"),
            "unexpected agy block reason: {agy_reason}"
        );
        let colab_item = out1
            .items
            .iter()
            .find(|i| i.target_id == "colab:colab-main")
            .expect("colab auth_failed item expected");
        let colab_reason = colab_item.format_block_reason(0, HookFormat::Claude);
        assert!(
            colab_reason.contains("colab-main")
                && colab_reason.contains("delegate colab login colab-main"),
            "unexpected colab block reason: {colab_reason}"
        );

        // 2. Recording dedup key in auth-remind.json suppresses repeated Stop Hook blocks for same
        //    authFailedEpoch, while `hook pending` still shows it until resolved.
        let mut remind_map = load_auth_remind(&state);
        remind_map
            .entry(format!("agy:guimondbuchinsky:{auth_ep}"))
            .or_default()
            .insert("ctrl-auth-1".to_string(), now);
        save_auth_remind(&state, &remind_map, now);

        let out2 = evaluate_core(&state, &cache, &payload, &cwd, now + 30, EvalMode::Check);
        assert!(
            !out2.items.iter().any(|i| i.target_id == "agy:guimondbuchinsky"),
            "already-reminded auth_failed must be deduplicated in EvalMode::Check"
        );
        let out_pending =
            evaluate_core(&state, &cache, &payload, &cwd, now + 30, EvalMode::Pending);
        assert!(
            out_pending
                .items
                .iter()
                .any(|i| i.target_id == "agy:guimondbuchinsky"),
            "unresolved auth_failed must stay visible in EvalMode::Pending"
        );

        // 3. Clearing authFailedEpoch (re-login) removes items from BOTH Check and Pending and prunes remind file.
        crate::agy_accounts::clear_slot_auth_failed_in(&state, "guimondbuchinsky").unwrap();
        write_json(
            cache.join("colab-status.json"),
            &json!({
                "schemaVersion": 1,
                "account": "colab-main",
                "accounts": [
                    {
                        "id": "colab-main",
                        "active": true,
                        "balance": 50.0,
                        "usageRate": 0.0,
                        "activeAssignments": 0
                    }
                ],
                "sessions": []
            }),
        )
        .unwrap();

        let out3 = evaluate_core(&state, &cache, &payload, &cwd, now + 60, EvalMode::Check);
        reconcile_auth_remind(&state, &out3.active_auth_fail_keys, now + 60);
        assert!(!out3.items.iter().any(|i| i.category == "auth_failed"));
        let out3_pending =
            evaluate_core(&state, &cache, &payload, &cwd, now + 60, EvalMode::Pending);
        assert!(!out3_pending.items.iter().any(|i| i.category == "auth_failed"));
        assert!(load_auth_remind(&state).is_empty());

        let _ = fs::remove_dir_all(&dir);
    }
}
