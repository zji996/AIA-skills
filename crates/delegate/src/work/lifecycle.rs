use super::*;

// ---------------------------------------------------------------------------
// Lifecycle hooks for start / reply / finish / result / apply / merge / clean
// ---------------------------------------------------------------------------

pub fn validate_work_id(raw: &str) -> Res<WorkItem> {
    let state = state_dir();
    let norm = normalize_work_id(raw).ok_or_else(|| {
        format!("invalid work id '{raw}' (expected W001...; list with: delegate work --all)")
    })?;
    let items = load_readonly_in(&state);
    items.into_iter().find(|w| w.id == norm).ok_or_else(|| {
        format!("work item '{norm}' not found (list with: delegate work --all)")
    })
}

/// Create a new `Wxxx` work item for `delegate start --card` or automatic write-task carding.
/// Created with `needs_verify = false` and no `owner` so successful `apply`/`land` closes it automatically.
pub fn create_auto_card_in(
    state: &Path,
    title: &str,
    repo_path: &Path,
    origin: &str,
) -> Res<WorkItem> {
    let clean_title = title.replace(['\n', '\r'], " ").trim().to_string();
    if clean_title.is_empty() {
        return Err("card title must not be empty".into());
    }
    let repo = if !repo_path.as_os_str().is_empty() {
        fs::canonicalize(repo_path)
            .unwrap_or_else(|_| repo_path.to_path_buf())
            .to_string_lossy()
            .into_owned()
    } else {
        current_repo_str()
    };
    fs::create_dir_all(state).map_err(|e| format!("{}: {e}", state.display()))?;
    let _guard = crate::locks::acquire_state(state).map_err(|e| e.to_string())?;
    let mut items = load_raw(state);
    let _ = migrate_legacy_locked(state, &mut items);
    let id = next_id_locked(state, &items);
    let now_iso = iso();
    let cur_caller = caller().unwrap_or_default();
    let eff_origin = if origin.trim().is_empty() {
        "auto"
    } else {
        origin.trim()
    };
    let item = WorkItem {
        id,
        title: clean_title,
        repo,
        repo_explicit: false,
        state: "ready".to_string(),
        needs_verify: false,
        created_at: now_iso.clone(),
        updated_at: now_iso.clone(),
        state_since: now_iso,
        origin: eff_origin.to_string(),
        caller: cur_caller,
        ..Default::default()
    };
    items.push(item.clone());
    save_raw(state, &items)?;
    Ok(item)
}

pub fn create_auto_card(title: &str, repo_path: &Path, origin: &str) -> Res<WorkItem> {
    touch_caller_session();
    create_auto_card_in(&state_dir(), title, repo_path, origin)
}

/// Remove a freshly auto-created card if `launch()` fails before attaching a run.
pub fn rollback_auto_card_in(state: &Path, work_id: &str) {
    let Ok(_guard) = crate::locks::acquire_state(state) else {
        return;
    };
    let mut items = load_raw(state);
    let before = items.len();
    items.retain(|w| !(w.id == work_id && w.runs.is_empty()));
    if items.len() != before {
        let _ = save_raw(state, &items);
    }
}

pub fn rollback_auto_card(work_id: &str) {
    rollback_auto_card_in(&state_dir(), work_id);
}

pub fn on_run_started(work_id: &str, run: &Path, meta: &Value) {
    let state = state_dir();
    let Some(norm) = normalize_work_id(work_id) else {
        return;
    };
    let Ok(_guard) = crate::locks::acquire_state(&state) else {
        eprintln!("delegate: work table lock failed on start ({norm})");
        return;
    };
    let mut items = load_raw(&state);
    let _ = migrate_legacy_locked(&state, &mut items);
    let rid = events::run_id_for(run, meta);
    let repo = events::repo_for_meta(meta);
    let now_iso = iso();
    if let Some(w) = items.iter_mut().find(|w| w.id == norm) {
        w.add_run(&rid, Some(run), Some(&repo));
        let run_caller = s(meta, "caller").trim();
        let eff_caller = if !run_caller.is_empty() {
            Some(run_caller.to_string())
        } else {
            caller()
        };
        if let Some(c) = eff_caller {
            w.caller = c;
        }
        w.cleaned = false;
        w.apply_conflicts.clear();
        w.defer_streak = 0;
        w.set_state("active", &now_iso);
        if let Err(err) = save_raw(&state, &items) {
            eprintln!("delegate: work table write failed on start ({norm}): {err}");
        }
    }
}

pub fn on_run_finished(run: &Path, meta: &Value, summary: &Value) {
    let state = state_dir();
    let rid = events::run_id_for(run, meta);
    let work_id = s(meta, "workId").to_string();
    let prefetch = prefetch_reconcile_for_state(&state, &[]);
    let outcome = {
        let Ok(_guard) = crate::locks::acquire_state(&state) else {
            return;
        };
        let mut items = load_raw(&state);
        if items.is_empty() && work_id.is_empty() {
            return;
        }
        let mut changed = migrate_legacy_locked(&state, &mut items);
        let now_iso = iso();
        let st = s(summary, "state");
        let is_question = b(summary, "question");

        if let Some(w) = items
            .iter_mut()
            .find(|w| (!work_id.is_empty() && w.id == work_id) || w.matches_run(&rid))
        {
            let repo = events::repo_for_meta(meta);
            w.add_run(&rid, Some(run), Some(&repo));
            let next_st: Option<&str> = if is_question
                || b(summary, "policyRefused")
                || matches!(
                    st,
                    "rejected" | "failed" | "launch_failed" | "malformed" | "timeout" | "stalled" | "killed" | "crashed"
                )
                || (st == "delivered"
                    && s(meta, "mode") == "write"
                    && delivered_pending_files(run, meta, summary) > 0)
                || st == "answered"
            {
                Some("attention")
            } else {
                None
            };
            if let Some(ns) = next_st {
                if w.state != "done" && w.set_state(ns, &now_iso) {
                    changed = true;
                }
            }
        }

        let rec = reconcile_all_locked_with_prefetch(&state, &mut items, None, Some(&prefetch));
        if changed || rec.changed {
            let _ = save_raw(&state, &items);
        }
        rec
    };
    let _ = emit_reconcile_events_and_dispatch(&state, &outcome);
}

pub fn on_runs_adopted(run_ids: &[String], work_ids: &[String], new_caller: &str) {
    if new_caller.trim().is_empty() || (run_ids.is_empty() && work_ids.is_empty()) {
        return;
    }
    let state = state_dir();
    if !work_path(&state).is_file() {
        return;
    }
    let Ok(_guard) = crate::locks::acquire_state(&state) else {
        return;
    };
    let mut items = load_raw(&state);
    let mut changed = false;
    let now_iso = iso();
    for w in &mut items {
        if w.state == "done" {
            continue;
        }
        let matched = work_ids.iter().any(|wid| !wid.is_empty() && w.id == *wid)
            || run_ids.iter().any(|rid| !rid.is_empty() && w.matches_run(rid));
        if matched && w.caller != new_caller {
            w.caller = new_caller.to_string();
            w.updated_at = now_iso.clone();
            changed = true;
        }
    }
    if changed {
        let _ = save_raw(&state, &items);
    }
}

pub fn on_run_result_read(run: &Path, meta: &Value) {
    let state = state_dir();
    if !work_path(&state).is_file() {
        return;
    }
    let rid = events::run_id_for(run, meta);
    let work_id = s(meta, "workId").to_string();
    let sum = json(run.join("summary.json"));
    if s(&sum, "state") != "answered"
        || b(&sum, "question")
        || b(&sum, "policyRefused")
        || s(meta, "mode") == "write"
    {
        return;
    }
    let prefetch = prefetch_reconcile_for_state(&state, &[]);
    let outcome = {
        let Ok(_guard) = crate::locks::acquire_state(&state) else {
            return;
        };
        let mut items = load_raw(&state);
        let mut changed = false;
        let now_iso = iso();
        if let Some(w) = items
            .iter_mut()
            .find(|w| (!work_id.is_empty() && w.id == work_id) || w.matches_run(&rid))
        {
            if w.state == "attention" {
                if w.has_open_closure() {
                    w.set_state("verify", &now_iso);
                } else {
                    w.closed_kind = "auto".into();
                    w.close_evidence = format!("read-only answered ({rid})");
                    w.set_state("done", &now_iso);
                }
                changed = true;
            }
        }
        let rec = reconcile_all_locked_with_prefetch(&state, &mut items, None, Some(&prefetch));
        if changed || rec.changed {
            let _ = save_raw(&state, &items);
        }
        rec
    };
    let _ = emit_reconcile_events_and_dispatch(&state, &outcome);
}

fn verify_reasons_with_extra(item: &WorkItem, extra: &[String]) -> Vec<String> {
    let mut parts = Vec::new();
    for r in extra {
        if !r.trim().is_empty() && !parts.contains(r) {
            parts.push(r.clone());
        }
    }
    if item.needs_verify {
        let label = "标记了 --needs-verify".to_string();
        if !parts.contains(&label) {
            parts.push(label);
        }
    }
    if !item.verify_on.is_empty() {
        parts.push(format!("{} 条闭环条件待满足", item.verify_on.len()));
    }
    if !item.artifacts.is_empty() {
        let first = &item.artifacts[0].path;
        if item.artifacts.len() == 1 {
            parts.push(format!("未接线产物 {first}"));
        } else {
            parts.push(format!("未接线产物 {} 等 {} 项", first, item.artifacts.len()));
        }
    }
    let pending = item.pending_followups();
    if pending > 0 {
        parts.push(format!("{pending} 条未完成待办"));
    }
    if parts.is_empty() {
        parts.push("待人工验过闭环".to_string());
    }
    parts
}

/// Walk a run's `parent` chain up to its root run, returning `[leaf_id, parent_id, ..., root_id]`.
/// Strictly read-only, zero locks, zero writes.
pub fn run_chain_ids_from_dir(run_dir: &Path, state: &Path) -> Vec<String> {
    let meta = json(run_dir.join("meta.json"));
    let rid = events::run_id_for(run_dir, &meta);
    let repo_hint = {
        let r = events::repo_for_meta(&meta);
        (!r.is_empty()).then_some(r)
    };
    let runs_parent = run_dir.parent();
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    if !rid.is_empty() && seen.insert(rid.clone()) {
        out.push(rid);
    }
    let mut cur_parent = s(&meta, "parent").trim().to_string();
    let empty_dirs = BTreeMap::new();
    for _ in 0..64 {
        if cur_parent.is_empty() || !seen.insert(cur_parent.clone()) {
            break;
        }
        out.push(cur_parent.clone());
        let next_meta = runs_parent
            .map(|p| p.join(&cur_parent).join("meta.json"))
            .filter(|p| p.is_file())
            .map(json)
            .or_else(|| {
                find_live_run_dir(&cur_parent, &empty_dirs, state)
                    .map(|d| json(d.join("meta.json")))
            })
            .or_else(|| find_archived_record(&cur_parent).map(|d| json(d.join("meta.json"))))
            .or_else(|| history_entry_for_run(&cur_parent, state, repo_hint.as_deref()));
        cur_parent = next_meta
            .as_ref()
            .map(|m| s(m, "parent").trim().to_string())
            .unwrap_or_default();
    }
    out
}

/// Walk a run ID's `parent` chain up to its root run without requiring a pre-resolved directory.
/// Strictly read-only, zero locks, zero writes.
pub fn run_chain_ids_for_ref(rid: &str, repo_hint: Option<&str>, state: &Path) -> Vec<String> {
    let trimmed = rid.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let empty_dirs = BTreeMap::new();
    if let Some(dir) = find_run_dir(trimmed, &empty_dirs, state) {
        return run_chain_ids_from_dir(&dir, state);
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut cur = trimmed.to_string();
    for _ in 0..64 {
        if cur.is_empty() || !seen.insert(cur.clone()) {
            break;
        }
        out.push(cur.clone());
        let next_meta = find_archived_record(&cur)
            .map(|d| json(d.join("meta.json")))
            .or_else(|| history_entry_for_run(&cur, state, repo_hint));
        cur = next_meta
            .as_ref()
            .map(|m| s(m, "parent").trim().to_string())
            .unwrap_or_default();
    }
    out
}

/// Compute the sorted, deduplicated list of work item IDs transitively blocked by a run
/// (matching any ID along its `parent` chain as well as any owning work item IDs).
/// Strictly pure in-memory calculation over `items`.
pub fn blocked_downstream_in(
    items: &[WorkItem],
    chain_ids: &[String],
    owning_work_ids: &[String],
) -> Vec<String> {
    if items.is_empty() || (chain_ids.is_empty() && owning_work_ids.is_empty()) {
        return Vec::new();
    }
    let by_id: HashMap<&str, &WorkItem> = items.iter().map(|w| (w.id.as_str(), w)).collect();

    let mut owning_set: HashSet<String> = HashSet::new();
    for wid in owning_work_ids {
        if let Some(norm) = normalize_work_id(wid) {
            owning_set.insert(norm);
        } else if !wid.is_empty() {
            owning_set.insert(wid.clone());
        }
    }
    for w in items {
        if chain_ids.iter().any(|cid| w.matches_run(cid)) {
            owning_set.insert(w.id.clone());
        }
    }

    // Build active blocking adjacency: upstream_work_id -> downstream_work_ids
    let mut adj: HashMap<String, Vec<String>> = HashMap::new();
    for w in items {
        if w.state == "done" {
            continue;
        }
        for cond in &w.wait_on {
            if let Some(raw) = cond.strip_prefix("work_applied:") {
                if let Some(u) = normalize_work_id(raw) {
                    if by_id
                        .get(u.as_str())
                        .is_some_and(|t| !t.applied && (t.state != "done" || is_replied_auto_closed(t)))
                    {
                        adj.entry(u).or_default().push(w.id.clone());
                    }
                }
            } else if let Some(raw) = cond.strip_prefix("work_closed:") {
                if let Some(u) = normalize_work_id(raw) {
                    if by_id.get(u.as_str()).is_some_and(|t| t.state != "done") {
                        adj.entry(u).or_default().push(w.id.clone());
                    }
                }
            } else if let Some(raw) = cond.strip_prefix("owner:") {
                if let Some(u) = normalize_work_id(raw) {
                    if by_id.get(u.as_str()).is_some_and(|t| t.state != "done") {
                        adj.entry(u).or_default().push(w.id.clone());
                    }
                }
            } else if let Some(rref) = cond.strip_prefix("run_applied:") {
                for u in items {
                    if (u.state == "done" && !is_replied_auto_closed(u)) || u.applied || u.id == w.id {
                        continue;
                    }
                    let u_matches = u.runs.iter().any(|r| run_id_matches(r, rref))
                        || (!u.note_root.is_empty() && run_id_matches(&u.note_root, rref));
                    if u_matches {
                        adj.entry(u.id.clone()).or_default().push(w.id.clone());
                    }
                }
            }
        }
    }

    // Seed direct downstream items blocked on this run chain or its owning work items.
    let mut queue: std::collections::VecDeque<String> = std::collections::VecDeque::new();
    let mut visited: HashSet<String> = HashSet::new();
    for w in items {
        if w.state == "done" || owning_set.contains(&w.id) {
            continue;
        }
        let directly_blocked = w.wait_on.iter().any(|cond| {
            if let Some(rref) = cond.strip_prefix("run_applied:") {
                return chain_ids.iter().any(|cid| run_id_matches(cid, rref));
            }
            if let Some(raw) = cond.strip_prefix("work_applied:") {
                if let Some(u) = normalize_work_id(raw) {
                    return owning_set.contains(&u)
                        && by_id
                            .get(u.as_str())
                            .is_none_or(|t| !t.applied && (t.state != "done" || is_replied_auto_closed(t)));
                }
            }
            if let Some(raw) = cond.strip_prefix("work_closed:") {
                if let Some(u) = normalize_work_id(raw) {
                    return owning_set.contains(&u)
                        && by_id.get(u.as_str()).is_none_or(|t| t.state != "done");
                }
            }
            if let Some(raw) = cond.strip_prefix("owner:") {
                if let Some(u) = normalize_work_id(raw) {
                    return owning_set.contains(&u)
                        && by_id.get(u.as_str()).is_none_or(|t| t.state != "done");
                }
            }
            false
        });
        if directly_blocked && visited.insert(w.id.clone()) {
            queue.push_back(w.id.clone());
        }
    }

    while let Some(cur) = queue.pop_front() {
        if let Some(nexts) = adj.get(&cur) {
            for n in nexts {
                if !owning_set.contains(n) && visited.insert(n.clone()) {
                    queue.push_back(n.clone());
                }
            }
        }
    }

    let mut out: Vec<String> = visited.into_iter().collect();
    out.sort();
    out
}

/// Compute transitive blocked downstream work item IDs for a run directory using a preloaded
/// read-only `items` snapshot (and optional `parent_map` to avoid redundant meta reads).
pub fn blocked_downstream_for_run_with_items(
    items: &[WorkItem],
    run_dir: &Path,
    meta: &Value,
    state: &Path,
    parent_map: Option<&HashMap<String, String>>,
) -> Vec<String> {
    if items.is_empty() {
        return Vec::new();
    }
    let rid = events::run_id_for(run_dir, meta);
    let chain_ids = if let Some(pmap) = parent_map {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        if !rid.is_empty() && seen.insert(rid.clone()) {
            out.push(rid.clone());
        }
        let mut cur = s(meta, "parent").trim().to_string();
        for _ in 0..64 {
            if cur.is_empty() || !seen.insert(cur.clone()) {
                break;
            }
            out.push(cur.clone());
            if let Some(next) = pmap.get(&cur) {
                cur = next.clone();
            } else {
                // Fall back to disk/archive/history for cleaned ancestors.
                let repo_str = events::repo_for_meta(meta);
                let tail = run_chain_ids_for_ref(
                    &cur,
                    (!repo_str.is_empty()).then_some(repo_str.as_str()),
                    state,
                );
                for t in tail.into_iter().skip(1) {
                    if seen.insert(t.clone()) {
                        out.push(t);
                    }
                }
                break;
            }
        }
        out
    } else {
        run_chain_ids_from_dir(run_dir, state)
    };
    let mut owning = Vec::new();
    let wid = s(meta, "workId").trim();
    if !wid.is_empty() {
        owning.push(wid.to_string());
    }
    blocked_downstream_in(items, &chain_ids, &owning)
}

/// Convenience wrapper loading `work.jsonl` read-only for a single run directory.
#[allow(dead_code)]
pub fn blocked_downstream_for_run(run_dir: &Path) -> Vec<String> {
    let state = state_dir();
    if !work_path(&state).is_file() {
        return Vec::new();
    }
    let items = load_readonly_in(&state);
    let meta = json(run_dir.join("meta.json"));
    blocked_downstream_for_run_with_items(&items, run_dir, &meta, &state, None)
}

pub fn ready_command_for(item: &WorkItem) -> String {
    if item.state == "verify" {
        return format!("delegate work close {} --evidence \"…\"", item.id);
    }
    if !item.brief.trim().is_empty() {
        format!("delegate start --work {} --prompt-file {}", item.id, item.brief)
    } else if let Some(ad) = &item.auto_dispatch {
        format!(
            "delegate start --work {} --prompt-file {}",
            item.id, ad.prompt_file
        )
    } else if item.is_unbriefed_unrun() {
        format!(
            "无任务说明：补 delegate work wait {} --brief <文件> 再派，或直接 delegate work close {} --evidence \"…\"",
            item.id, item.id
        )
    } else {
        format!(
            "delegate start --work {} {}",
            item.id,
            shell_quote(&clip_chars(&item.title, 36))
        )
    }
}

#[derive(Clone, Debug, Default)]
pub struct ApplyWorkOptions {
    pub closes_work_id: Option<String>,
    pub keep_open: bool,
    pub forced: bool,
    /// Run IDs that landed as git commits (`--commit`, `--keep-commits`, or detected in HEAD).
    pub committed_runs: HashSet<String>,
    /// Run IDs whose post-apply verification failed.
    pub verify_failed_runs: HashSet<String>,
    /// Run IDs whose `apply --merge` left conflict markers (run_id -> marked file paths).
    pub conflict_marker_runs: HashMap<String, Vec<String>>,
}

fn format_apply_evidence(rid: &str, head: &str, committed: bool) -> String {
    let short_head = if head.len() >= 7 { &head[..7] } else { head };
    if committed {
        if short_head.is_empty() {
            format!("applied {rid}")
        } else {
            format!("applied {rid} ({short_head})")
        }
    } else if short_head.is_empty() {
        format!("applied {rid} (working-tree)")
    } else {
        format!("applied {rid} (working-tree @ {short_head})")
    }
}

fn run_rejected_or_failed_reason(
    rid: &str,
    rdir: Option<&Path>,
    verify_failed: bool,
    forced: bool,
) -> Option<String> {
    if verify_failed {
        return Some(format!("合并后验收未通过（{}）", short_run_id(rid)));
    }
    let dir = rdir?;
    let st = runs::state(dir);
    let sum = json(dir.join("summary.json"));
    let sum_st = s(&sum, "state");
    let accept_failed = sum["accept"].is_object() && sum["accept"]["ok"] == json!(false);
    if st == "rejected"
        || sum_st == "rejected"
        || accept_failed
        || b(&sum, "policyRefused")
        || matches!(
            st.as_str(),
            "failed" | "launch_failed" | "timeout" | "stalled" | "malformed" | "killed" | "crashed"
        )
    {
        let prefix = if forced { "--force 合入了" } else { "合入了" };
        return Some(format!(
            "{prefix}被拒或验收未通过的运行 {}",
            short_run_id(rid)
        ));
    }
    None
}

pub(super) fn other_active_or_question_run_reasons(
    w: &WorkItem,
    applied_ids: &HashSet<String>,
    extra_runs_dirs: &[PathBuf],
    state: &Path,
) -> Vec<String> {
    let mut reasons = Vec::new();
    let mut checked = HashSet::new();
    let mut inspect_dir = |other_rid: &str, rdir: &Path| {
        if applied_ids.contains(other_rid) || !checked.insert(other_rid.to_string()) {
            return;
        }
        if rdir.join(".applied").exists() || rdir.join(".applied-cleaned").exists() {
            return;
        }
        let st = runs::state(rdir);
        if runs::active(&st) {
            reasons.push(format!("仍有在跑中的运行 {}", short_run_id(other_rid)));
        } else {
            let meta = json(rdir.join("meta.json"));
            let sum = json(rdir.join("summary.json"));
            let is_replied = !s(&meta, "repliedAt").trim().is_empty();
            let is_adopted = !s(&meta, "scoutAdoptedBy").trim().is_empty() || b(&sum, "scoutAdopted");
            if b(&sum, "question") && !is_replied && !is_adopted {
                reasons.push(format!("仍有提问中的运行 {}", short_run_id(other_rid)));
            }
        }
    };
    for other_rid in &w.runs {
        if applied_ids.contains(other_rid) {
            continue;
        }
        if let Some(rdir) = find_live_run_dir(other_rid, &w.run_dirs, state) {
            inspect_dir(other_rid, &rdir);
        }
    }
    for parent_dir in extra_runs_dirs {
        for cand in runs::all_runs_in(parent_dir) {
            let m = json(cand.join("meta.json"));
            if s(&m, "workId") != w.id {
                continue;
            }
            let cand_id = events::run_id_for(&cand, &m);
            if !cand_id.is_empty() {
                inspect_dir(&cand_id, &cand);
            }
        }
    }
    reasons
}

/// Called after `delegate apply` succeeds on one or more runs (default options).
pub fn on_runs_applied(
    applied_runs: &[(PathBuf, Value, Value)],
    closes_work_id: Option<&str>,
) -> Vec<String> {
    let mut opts = ApplyWorkOptions {
        closes_work_id: closes_work_id.map(str::to_string),
        ..Default::default()
    };
    for (run_dir, meta, applied_json) in applied_runs {
        if matches!(s(applied_json, "appliedBy"), "detected" | "manual") {
            opts.committed_runs.insert(events::run_id_for(run_dir, meta));
        }
    }
    on_runs_applied_with_options(applied_runs, &opts)
}

/// Called after `delegate apply` succeeds on one or more runs.
/// Returns 0..=4 timely hint lines for stdout tail (each with a Host-written pointer).
pub fn on_runs_applied_with_options(
    applied_runs: &[(PathBuf, Value, Value)],
    opts: &ApplyWorkOptions,
) -> Vec<String> {
    let state = state_dir();
    let closes_norm = opts
        .closes_work_id
        .as_deref()
        .and_then(normalize_work_id);
    let mut hints: Vec<String> = Vec::new();

    struct EffectiveRun {
        rid: String,
        wid: String,
        rdir: Option<PathBuf>,
        head: String,
        chain_ids: Vec<String>,
        committed: bool,
        verify_failed: bool,
        conflict_markers: Vec<String>,
    }

    // Expand merged source runs and parent chains so leaf applies match root-linked work items.
    let mut effective_runs: Vec<EffectiveRun> = Vec::new();
    let mut all_applied_ids: HashSet<String> = HashSet::new();
    let mut extra_runs_dirs: Vec<PathBuf> = Vec::new();
    for (run_dir, meta, applied_json) in applied_runs {
        let rid = events::run_id_for(run_dir, meta);
        let head = s(applied_json, "head").to_string();
        let wid = s(meta, "workId").to_string();
        let chain_ids = run_chain_ids_from_dir(run_dir, &state);
        for cid in &chain_ids {
            all_applied_ids.insert(cid.clone());
        }
        all_applied_ids.insert(rid.clone());
        if let Some(p) = run_dir.parent() {
            let pb = p.to_path_buf();
            if !extra_runs_dirs.contains(&pb) {
                extra_runs_dirs.push(pb);
            }
        }
        let committed = opts.committed_runs.contains(&rid)
            || matches!(s(applied_json, "appliedBy"), "detected" | "manual");
        let verify_failed = opts.verify_failed_runs.contains(&rid);
        let superseded_by = s(applied_json, "supersededBy");
        let conflict_markers = opts
            .conflict_marker_runs
            .get(&rid)
            .or_else(|| {
                (!superseded_by.is_empty())
                    .then(|| opts.conflict_marker_runs.get(superseded_by))
                    .flatten()
            })
            .cloned()
            .unwrap_or_else(|| run_conflict_markers(run_dir));
        effective_runs.push(EffectiveRun {
            rid: rid.clone(),
            wid,
            rdir: Some(run_dir.clone()),
            head: head.clone(),
            chain_ids,
            committed,
            verify_failed,
            conflict_markers: conflict_markers.clone(),
        });

        if b(meta, "isMerge") {
            let report = json(run_dir.join("merge-report.json"));
            let parent_runs = run_dir.parent().unwrap_or(Path::new("/"));
            for item in report["items"].as_array().into_iter().flatten() {
                if s(item, "status") != "MERGED" {
                    continue;
                }
                let src_id = s(item, "run");
                if src_id.is_empty() {
                    continue;
                }
                let src_dir = parent_runs.join(src_id);
                let src_meta = json(src_dir.join("meta.json"));
                let src_wid = s(&src_meta, "workId").to_string();
                let src_chain = if src_dir.is_dir() {
                    run_chain_ids_from_dir(&src_dir, &state)
                } else {
                    run_chain_ids_for_ref(src_id, None, &state)
                };
                for cid in &src_chain {
                    all_applied_ids.insert(cid.clone());
                }
                all_applied_ids.insert(src_id.to_string());
                let src_conflicts = opts
                    .conflict_marker_runs
                    .get(src_id)
                    .cloned()
                    .unwrap_or_else(|| {
                        if !conflict_markers.is_empty() {
                            conflict_markers.clone()
                        } else if src_dir.is_dir() {
                            run_conflict_markers(&src_dir)
                        } else {
                            Vec::new()
                        }
                    });
                effective_runs.push(EffectiveRun {
                    rid: src_id.to_string(),
                    wid: src_wid,
                    rdir: src_dir.is_dir().then_some(src_dir),
                    head: head.clone(),
                    chain_ids: src_chain,
                    committed,
                    verify_failed,
                    conflict_markers: src_conflicts,
                });
            }
        }
    }

    let prefetch = prefetch_reconcile_for_state(&state, &[]);
    let (outcome, verify_stays, conflict_stays, auto_closed, owner_gate_hints) = {
        let Ok(_guard) = crate::locks::acquire_state(&state) else {
            return hints;
        };
        let mut items = load_raw(&state);
        if items.is_empty() && closes_norm.is_none() {
            return hints;
        }
        let mut changed = migrate_legacy_locked(&state, &mut items);
        let now_iso = iso();
        let mut stays: Vec<(WorkItem, Vec<String>)> = Vec::new();
        let mut conflict_stays: Vec<(WorkItem, String, Vec<String>)> = Vec::new();
        let mut closed: Vec<WorkItem> = Vec::new();
        let mut handled_work_ids: HashSet<String> = HashSet::new();

        for er in &effective_runs {
            let Some(pos) = items.iter().position(|w| {
                (!er.wid.is_empty() && w.id == er.wid)
                    || er.chain_ids.iter().any(|cid| w.matches_run(cid))
            }) else {
                continue;
            };
            let w = &mut items[pos];
            if !er.conflict_markers.is_empty() {
                w.applied = false;
                w.apply_conflicts = er.conflict_markers.clone();
                w.defer_streak = 0;
                w.run_defers.remove(&er.rid);
                w.clear_claims_for_run(&er.rid);
                for cid in &er.chain_ids {
                    w.run_defers.remove(cid);
                    w.clear_claims_for_run(cid);
                }
                w.clear_claim();
                if let Some(dir) = &er.rdir {
                    w.add_run(&er.rid, Some(dir), None);
                }
                changed = true;
                if !handled_work_ids.insert(w.id.clone()) {
                    continue;
                }
                if w.owner.is_none() {
                    w.set_state("attention", &now_iso);
                }
                conflict_stays.push((w.clone(), er.rid.clone(), er.conflict_markers.clone()));
                continue;
            }
            w.applied = true;
            w.apply_conflicts.clear();
            w.defer_streak = 0;
            w.run_defers.remove(&er.rid);
            w.clear_claims_for_run(&er.rid);
            for cid in &er.chain_ids {
                w.run_defers.remove(cid);
                w.clear_claims_for_run(cid);
            }
            w.clear_claim();
            if let Some(dir) = &er.rdir {
                w.add_run(&er.rid, Some(dir), None);
            }
            changed = true;
            if !handled_work_ids.insert(w.id.clone()) {
                continue;
            }
            let explicit_close = closes_norm.as_deref() == Some(w.id.as_str());
            let evidence = format_apply_evidence(&er.rid, &er.head, er.committed);

            if explicit_close {
                w.closed_kind = "closed".into();
                w.close_evidence = evidence;
                w.set_state("done", &now_iso);
                closed.push(w.clone());
                continue;
            }

            // Collect all structured reasons that prevent automatic closure.
            let mut block_reasons: Vec<String> = Vec::new();
            if w.owner.is_some() {
                block_reasons.push("所有者项需人工闭环".to_string());
            }
            if opts.keep_open {
                block_reasons.push("指定了 apply --keep-open".to_string());
            }
            if let Some(rej_reason) = run_rejected_or_failed_reason(
                &er.rid,
                er.rdir.as_deref(),
                er.verify_failed,
                opts.forced,
            ) {
                block_reasons.push(rej_reason);
            }
            let active_reasons = other_active_or_question_run_reasons(
                w,
                &all_applied_ids,
                &extra_runs_dirs,
                &state,
            );
            block_reasons.extend(active_reasons);

            if !w.has_open_closure() && block_reasons.is_empty() {
                w.closed_kind = "auto".into();
                w.close_evidence = evidence;
                w.set_state("done", &now_iso);
                closed.push(w.clone());
            } else {
                if w.owner.is_none() {
                    w.set_state("verify", &now_iso);
                }
                let full_reasons = verify_reasons_with_extra(w, &block_reasons);
                stays.push((w.clone(), full_reasons));
            }
        }

        // Handle explicit `--closes <Wxx>` even if the applied run wasn't pre-linked to Wxx
        let any_conflict = effective_runs.iter().any(|e| !e.conflict_markers.is_empty());
        if let Some(cid) = &closes_norm {
            if !any_conflict && !closed.iter().any(|w| w.id == *cid) {
                if let Some(w) = items.iter_mut().find(|w| w.id == *cid) {
                    let first_rid = effective_runs
                        .first()
                        .map(|e| e.rid.as_str())
                        .unwrap_or("");
                    let first_head = effective_runs
                        .first()
                        .map(|e| e.head.as_str())
                        .unwrap_or("");
                    let first_committed = effective_runs
                        .first()
                        .is_some_and(|e| e.committed);
                    w.applied = true;
                    w.apply_conflicts.clear();
                    w.defer_streak = 0;
                    w.clear_all_claims();
                    w.closed_kind = "closed".into();
                    w.close_evidence = format_apply_evidence(first_rid, first_head, first_committed);
                    w.set_state("done", &now_iso);
                    closed.push(w.clone());
                    changed = true;
                }
            }
        }

        let rec = reconcile_all_locked_with_prefetch(&state, &mut items, None, Some(&prefetch));
        let mut final_stays: Vec<(WorkItem, Vec<String>)> = Vec::new();
        for (s_item, reasons) in stays {
            if let Some(cur) = items.iter().find(|w| w.id == s_item.id) {
                if cur.state == "done" {
                    if !closed.iter().any(|c| c.id == cur.id) {
                        closed.push(cur.clone());
                    }
                } else {
                    final_stays.push((cur.clone(), reasons));
                }
            }
        }
        let now_epoch = epoch() as i64;
        let mut affected_wids: HashSet<String> = HashSet::new();
        for w in &closed {
            affected_wids.insert(w.id.clone());
        }
        for (w, _) in &final_stays {
            affected_wids.insert(w.id.clone());
        }
        if let Some(cid) = &closes_norm {
            affected_wids.insert(cid.clone());
        }
        let mut owner_gates: Vec<String> = Vec::new();
        let mut seen_gates: HashSet<(String, String)> = HashSet::new();
        // (a) Downstream blocked items whose engineering prerequisites are now met and ONLY an open owner:Qxx remains
        for w in &items {
            if w.owner.is_some() || w.state != "blocked" {
                continue;
            }
            let references_applied = w.wait_on.iter().any(|c| {
                c.strip_prefix("run_applied:")
                    .or_else(|| c.strip_prefix("run_delivered:"))
                    .is_some_and(|r| all_applied_ids.iter().any(|aid| run_id_matches(aid, r)))
                    || c.strip_prefix("work_applied:")
                        .or_else(|| c.strip_prefix("work_closed:"))
                        .and_then(normalize_work_id)
                        .is_some_and(|u| affected_wids.contains(&u))
            });
            if !references_applied {
                continue;
            }
            if let Some(q) = sole_open_owner_blocker(&w.wait_on, w, &items, &state, now_epoch) {
                if seen_gates.insert((q.id.clone(), w.id.clone())) {
                    owner_gates.push(format_sole_owner_gate_hint(q, &w.id));
                }
            }
        }
        // (b) Items entering/staying in `verify` whose `verify_on` has ONLY an open owner:Qxx left
        for (w, _) in &final_stays {
            if w.state == "verify" && !w.verify_on.is_empty() {
                if let Some(q) = sole_open_owner_blocker(&w.verify_on, w, &items, &state, now_epoch)
                {
                    if seen_gates.insert((q.id.clone(), w.id.clone())) {
                        owner_gates.push(format_sole_owner_gate_hint(q, &w.id));
                    }
                }
            }
        }
        if changed || rec.changed {
            let _ = save_raw(&state, &items);
        }
        (rec, final_stays, conflict_stays, closed, owner_gates)
    };

    let dispatched = emit_reconcile_events_and_dispatch(&state, &outcome);

    // 0. Conflict-marker merges (never auto-closed)
    for (w, rid, files) in conflict_stays.iter().take(2) {
        let files_str = clip_chars(&files.join("、"), 36);
        hints.push(format!(
            "工作项 [{}] 合入中（有冲突）（{}）· 解冲突后：delegate work close {} --evidence \"…\"，或撤销后：delegate reply {} --sync=agent \"…\"（卡片：delegate work show {}）",
            w.id, files_str, w.id, rid, w.id
        ));
    }

    // 1. Unlocked (ready) downstream items
    for w in outcome.unlocked_ready.iter().take(3) {
        let cmd = ready_command_for(w);
        hints.push(format!(
            "已解锁 [{}] {} → {}（卡片：delegate work show {}）",
            w.id,
            clip_chars(&w.title, 30),
            cmd,
            w.id
        ));
    }

    // 2. Auto-dispatched downstream items
    for (w, res) in dispatched.iter().take(3) {
        match res {
            Ok(new_run) => {
                let repo_suffix = if !w.repo.is_empty() {
                    format!(" · 仓库 {}", short_repo_name(&w.repo))
                } else {
                    String::new()
                };
                hints.push(format!(
                    "已自动派发 [{}] {} -> {}{}（卡片：delegate work show {}）",
                    w.id,
                    clip_chars(&w.title, 28),
                    new_run,
                    repo_suffix,
                    w.id
                ));
            }
            Err(err) => {
                hints.push(format!(
                    "自动派发失败 [{}] {}（{}）→ {}（卡片：delegate work show {}）",
                    w.id,
                    clip_chars(&w.title, 24),
                    clip_chars(err, 40),
                    ready_command_for(w),
                    w.id
                ));
            }
        }
    }

    // 3. Work item stayed open (`verify` or kept `active`/`attention` due to other runs/owner)
    for (w, reasons) in verify_stays.iter().take(2) {
        let why = reasons.join("；");
        if w.state == "verify" {
            hints.push(format!(
                "工作项 [{}] 留在 verify（已合入待结项：{}）· 闭环：delegate work close {} --evidence \"…\"（卡片：delegate work show {}）",
                w.id, why, w.id, w.id
            ));
        } else {
            hints.push(format!(
                "工作项 [{}] 未自动关闭，保持 {}（{}）（卡片：delegate work show {}）",
                w.id, w.state, why, w.id
            ));
        }
    }

    // 4. Closed / auto-closed work items
    for w in auto_closed.iter().take(2) {
        let verb = if w.closed_kind == "auto" {
            "已自动关闭工作项"
        } else {
            "已关闭工作项"
        };
        hints.push(format!(
            "{verb} [{}] {}（{} · 卡片：delegate work show {}）",
            w.id,
            clip_chars(&w.title, 30),
            w.close_evidence,
            w.id
        ));
    }

    if !owner_gate_hints.is_empty() {
        hints.truncate(3);
        if let Some(h) = owner_gate_hints.into_iter().next() {
            hints.push(h);
        }
    } else {
        hints.truncate(4);
    }
    hints
}


/// Called by `clean` when removing a run directory.
/// Updates `cleaned` flag and returns 1 confirmation line (<= 80 chars) if the work item
/// remains active/verify/open across clean. NEVER blocks clean, NEVER emits Stop hook alert.
pub fn on_run_cleaned(run: &Path, meta: &Value) -> Option<String> {
    let state = state_dir();
    if !work_path(&state).is_file() {
        return None;
    }
    let rid = events::run_id_for(run, meta);
    let wid = s(meta, "workId").to_string();
    let parent_dir = run.parent();

    let prefetch = prefetch_reconcile_for_state(&state, &[]);
    let (snapshot, outcome) = {
        let Ok(_guard) = crate::locks::acquire_state(&state) else {
            return None;
        };
        let mut items = load_raw(&state);
        let now_iso = iso();
        let has_conflict_markers = run_has_conflict_markers(run);
        let is_applied = !is_meta_replied(meta)
            && !has_conflict_markers
            && !is_applied_marker_superseded(run)
            && (run.join(".applied").exists()
                || run.join(".applied-cleaned").exists()
                || !s(meta, "appliedAt").is_empty());
        let mut snap: Option<WorkItem> = None;
        let mut changed = false;
        let mut target_pos: Option<usize> = None;
        if let Some(pos) = items
            .iter()
            .position(|w| (!wid.is_empty() && w.id == wid) || w.matches_run(&rid))
        {
            target_pos = Some(pos);
            let entry = &mut items[pos];
            if is_applied {
                entry.applied = true;
            }
            entry.clear_claims_for_run(&rid);
            let others_live = entry.runs.iter().any(|other| {
                other != &rid
                    && parent_dir.is_some_and(|p| {
                        let cand = p.join(other);
                        cand.join("meta.json").is_file() && !is_archived_run_dir(&cand)
                    })
            });
            if !others_live {
                entry.cleaned = true;
                entry.clear_all_claims();
            }
            entry.updated_at = now_iso;
            changed = true;
        }
        // Reconcile immediately treating `rid` as already cleaned (before trash rename),
        // so cleaned runs never keep a work item stuck in `attention` and applied runs
        // unlock downstream `run_applied:<rid>` dependencies right away.
        let outcome = if is_applied || target_pos.is_some() {
            let o = reconcile_all_locked_with_prefetch(
                &state,
                &mut items,
                Some(&rid),
                Some(&prefetch),
            );
            if o.changed {
                changed = true;
            }
            Some(o)
        } else {
            None
        };
        if let Some(pos) = target_pos {
            snap = Some(items[pos].clone());
        }
        if changed {
            let _ = save_raw(&state, &items);
        }
        (snap, outcome)
    };
    if let Some(o) = &outcome {
        let _ = emit_reconcile_events_and_dispatch(&state, o);
    }

    if let Some(snapshot) = snapshot {
        if snapshot.state != "done" {
            return Some(format!(
                "工作项保留：[{}] {}（{} · 卡片：delegate work show {}）",
                snapshot.id,
                clip_chars(&snapshot.title, 22),
                snapshot.state,
                snapshot.id
            ));
        }
    }
    None
}

/// Called after `delegate reply` (including `reply --now`) launches `child` from `parent`.
/// - Clears any active claim/defer on `parent` (and its reply chain).
/// - For materialized work items covering only the previous round (without explicit `workId`
///   carry-over or open closure), automatically closes the item as `done` with `child` as evidence.
/// - For explicit work items (`workId` carried over or `origin != "materialize"`), attaches `child`
///   and reconciles state (`active`).
pub fn on_run_replied(parent: &Path, child: &Path) {
    let state = state_dir();
    if !work_path(&state).is_file() {
        return;
    }
    let parent_meta = json(parent.join("meta.json"));
    let child_meta = json(child.join("meta.json"));
    let parent_id = events::run_id_for(parent, &parent_meta);
    let child_id = events::run_id_for(child, &child_meta);
    let parent_wid = s(&parent_meta, "workId").to_string();
    let child_wid = s(&child_meta, "workId").to_string();
    let repo = events::repo_for_meta(&child_meta);
    let chain_ids = run_chain_ids_from_dir(parent, &state);

    let mut extra_owned: Vec<(String, String)> = Vec::new();
    let existing_items = load_raw(&state);
    let mut extra_repos: Vec<String> = vec![repo.clone()];
    for it in &existing_items {
        if !it.repo.is_empty() && !extra_repos.contains(&it.repo) {
            extra_repos.push(it.repo.clone());
        }
    }
    for er in &extra_repos {
        if !child_id.is_empty() {
            extra_owned.push((er.clone(), format!("run_applied:{child_id}")));
        }
        if !parent_id.is_empty() {
            extra_owned.push((er.clone(), format!("run_applied:{parent_id}")));
        }
    }
    let extra_refs: Vec<(&str, &str)> = extra_owned
        .iter()
        .map(|(r, c)| (r.as_str(), c.as_str()))
        .collect();
    let prefetch = prefetch_reconcile_conditions(&state, &existing_items, &extra_refs);
    let outcome = {
        let Ok(_guard) = crate::locks::acquire_state(&state) else {
            return;
        };
        let mut items = load_raw(&state);
        let now_iso = iso();
        let mut changed = false;
        for w in &mut items {
            if w.state == "done" {
                continue;
            }
            let matched = (!parent_wid.is_empty() && w.id == parent_wid)
                || (!child_wid.is_empty() && w.id == child_wid)
                || w.matches_run(&parent_id)
                || chain_ids.iter().any(|cid| w.matches_run(cid));
            if !matched {
                continue;
            }
            let mut item_changed = w.clear_claims_for_run(&parent_id);
            for cid in &chain_ids {
                if w.clear_claims_for_run(cid) {
                    item_changed = true;
                }
                if w.run_defers.remove(cid).is_some() {
                    item_changed = true;
                }
            }
            if w.run_defers.remove(&parent_id).is_some() {
                item_changed = true;
            }
            if w.clear_claim() {
                item_changed = true;
            }
            let is_explicit_tracking = (!child_wid.is_empty() && w.id == child_wid)
                || (!parent_wid.is_empty() && w.id == parent_wid)
                || w.origin != "materialize";
            if !is_explicit_tracking && w.owner.is_none() && !w.has_open_closure() {
                w.closed_kind = "auto".into();
                w.close_evidence = if !child_id.is_empty() {
                    format!("replied -> {child_id}")
                } else {
                    format!("replied {parent_id}")
                };
                w.defer_streak = 0;
                w.defer_until.clear();
                w.clear_all_claims();
                w.set_state("done", &now_iso);
                item_changed = true;
            } else {
                if !child_id.is_empty() {
                    w.add_run(&child_id, Some(child), (!repo.is_empty()).then_some(repo.as_str()));
                    w.applied = false;
                    w.apply_conflicts.clear();
                    item_changed = true;
                }
                if w.state == "deferred" {
                    w.defer_until.clear();
                    item_changed = true;
                }
            }
            if item_changed {
                w.updated_at = now_iso.clone();
                changed = true;
            }
        }
        if changed {
            let o = reconcile_all_locked_with_prefetch(&state, &mut items, None, Some(&prefetch));
            let _ = save_raw(&state, &items);
            Some(o)
        } else {
            None
        }
    };
    if let Some(o) = &outcome {
        let _ = emit_reconcile_events_and_dispatch(&state, o);
    }
}

/// Called by `delegate stop` to clear any active claim on the stopped run / work item.
pub fn on_run_stopped(run: &Path) {
    let state = state_dir();
    if !work_path(&state).is_file() {
        return;
    }
    let meta = json(run.join("meta.json"));
    let rid = events::run_id_for(run, &meta);
    let wid = s(&meta, "workId").to_string();
    let chain_ids = run_chain_ids_from_dir(run, &state);
    let Ok(_guard) = crate::locks::acquire_state(&state) else {
        return;
    };
    let mut items = load_raw(&state);
    let now_iso = iso();
    let mut changed = false;
    for w in &mut items {
        if w.state == "done" {
            continue;
        }
        let matched = (!wid.is_empty() && w.id == wid)
            || w.matches_run(&rid)
            || chain_ids.iter().any(|cid| w.matches_run(cid));
        if !matched {
            continue;
        }
        let mut item_changed = w.clear_claims_for_run(&rid);
        for cid in &chain_ids {
            if w.clear_claims_for_run(cid) {
                item_changed = true;
            }
        }
        if w.clear_claim() {
            item_changed = true;
        }
        if item_changed {
            w.updated_at = now_iso.clone();
            changed = true;
        }
    }
    if changed {
        let _ = save_raw(&state, &items);
    }
}

/// Called when a two-step write run adopts a scout run's map; auto-closes any open work item
/// attached to the scout run with evidence `地图已采用`.
pub fn on_scout_adopted(scout_dir: &Path, writer_id: Option<&str>) {
    let state = state_dir();
    if !work_path(&state).is_file() {
        return;
    }
    let smeta = json(scout_dir.join("meta.json"));
    let sid = events::run_id_for(scout_dir, &smeta);
    if sid.is_empty() {
        return;
    }
    let Ok(_guard) = crate::locks::acquire_state(&state) else {
        return;
    };
    let mut items = load_raw(&state);
    let now_iso = iso();
    let mut changed = false;
    for w in &mut items {
        if w.state == "done" || w.owner.is_some() || w.has_open_closure() {
            continue;
        }
        if !w.matches_run(&sid) {
            continue;
        }
        w.closed_kind = "auto".into();
        w.close_evidence = match writer_id.filter(|id| !id.trim().is_empty()) {
            Some(wid) => format!("地图已采用（{wid}）"),
            None => "地图已采用".into(),
        };
        w.defer_streak = 0;
        w.defer_until.clear();
        w.clear_all_claims();
        w.set_state("done", &now_iso);
        changed = true;
    }
    if changed {
        let _ = save_raw(&state, &items);
    }
}

