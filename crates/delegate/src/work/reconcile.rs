use super::*;

#[derive(Clone, Debug)]
pub(super) struct FillCandidate {
    pub(super) item: WorkItem,
    pub(super) active_writes: usize,
}

pub(super) struct ReconcileOutcome {
    pub(super) changed: bool,
    pub(super) unlocked_ready: Vec<WorkItem>,
    pub(super) to_auto_dispatch: Vec<WorkItem>,
    pub(super) to_fill_dispatch: Vec<FillCandidate>,
    pub(super) defer_expired: Vec<WorkItem>,
    pub(super) stale_items: Vec<(WorkItem, String)>,
}

pub(super) fn canonical_repo_key(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    fs::canonicalize(trimmed)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| trimmed.trim_end_matches('/').to_string())
}

fn load_repo_fill_and_hotspots(repo: &str) -> Option<(crate::config::FillConfig, Vec<String>)> {
    let trimmed = repo.trim();
    if trimmed.is_empty() {
        return None;
    }
    let cfg_path = Path::new(trimmed).join(".delegate.json");
    let doc = crate::config::read_file(&cfg_path).ok().flatten()?;
    let fill = crate::config::parse_fill_config(doc.get("fill"))?;
    let hotspots = crate::config::parse_hotspots_config(doc.get("hotspots"));
    Some((fill, hotspots))
}

fn waiting_out_degree(id: &str, items: &[WorkItem]) -> usize {
    items
        .iter()
        .filter(|w| {
            w.state != "done"
                && w.wait_on.iter().any(|c| {
                    c.strip_prefix("work_closed:")
                        .or_else(|| c.strip_prefix("work_applied:"))
                        .and_then(normalize_work_id)
                        .as_deref()
                        == Some(id)
                })
        })
        .count()
}

pub(super) fn select_fill_candidates(
    state: &Path,
    items: &[WorkItem],
    exclude_run: Option<&str>,
    already_dispatched_ids: &HashSet<String>,
) -> Vec<FillCandidate> {
    // Collect distinct canonical repos that have at least one potentially eligible ready item.
    let mut candidate_repos: Vec<String> = Vec::new();
    let mut seen_repos: HashSet<String> = HashSet::new();
    for item in items {
        if item.owner.is_some()
            || item.state != "ready"
            || item.brief.trim().is_empty()
            || !WORK_CLASSES.contains(&item.class.as_str())
            || already_dispatched_ids.contains(&item.id)
        {
            continue;
        }
        let Some(ad) = &item.auto_dispatch else {
            continue;
        };
        if !ad.dispatched_run.is_empty() || is_readonly_start_args(&ad.start_args) {
            continue;
        }
        let target_repo = resolve_auto_dispatch_repo(item, items, state);
        let rkey = canonical_repo_key(if !target_repo.is_empty() {
            &target_repo
        } else {
            &item.repo
        });
        if !rkey.is_empty() && seen_repos.insert(rkey.clone()) {
            candidate_repos.push(rkey);
        }
    }
    if candidate_repos.is_empty() {
        return Vec::new();
    }
    candidate_repos.sort();

    // Pre-scan live active write runs once across registered repo run dirs & item run_dirs.
    let mut seen_run_dirs: HashSet<PathBuf> = HashSet::new();
    let mut active_runs_by_repo: HashMap<String, Vec<(String, PathBuf, Value)>> = HashMap::new();
    let mut inspect_run_dir = |rdir: PathBuf, fallback_repo: &str| {
        let canon_dir = fs::canonicalize(&rdir).unwrap_or_else(|_| rdir.clone());
        if !seen_run_dirs.insert(canon_dir) {
            return;
        }
        if !rdir.join("meta.json").is_file() || is_archived_run_dir(&rdir) {
            return;
        }
        let meta = json(rdir.join("meta.json"));
        let rid = notes::run_id(&rdir, &meta);
        if rid.is_empty() || exclude_run.is_some_and(|ex| ex == rid) {
            return;
        }
        let st = runs::state(&rdir);
        if !runs::active(&st) {
            return;
        }
        // Read-only / scout / research runs never count against fill.target.
        if s(&meta, "mode") == "read-only" {
            return;
        }
        let run_repo = {
            let from_meta = events::repo_for_meta(&meta);
            if !from_meta.is_empty() {
                canonical_repo_key(&from_meta)
            } else {
                canonical_repo_key(fallback_repo)
            }
        };
        if !run_repo.is_empty() && seen_repos.contains(&run_repo) {
            active_runs_by_repo
                .entry(run_repo)
                .or_default()
                .push((rid, rdir, meta));
        }
    };

    for (repo_root, runs_dir) in registered_repo_runs(state) {
        if !runs_dir.is_dir() {
            continue;
        }
        let fallback = repo_root.to_string_lossy().into_owned();
        if let Ok(rd) = fs::read_dir(&runs_dir) {
            for ent in rd.flatten() {
                let p = ent.path();
                if p.is_dir() {
                    inspect_run_dir(p, &fallback);
                }
            }
        }
    }
    for item in items {
        for dir_s in item.run_dirs.values() {
            let p = PathBuf::from(dir_s);
            if p.is_dir() {
                inspect_run_dir(p, &item.repo);
            }
        }
    }

    let mut out = Vec::new();
    for rkey in candidate_repos {
        let Some((fill_cfg, hotspots)) = load_repo_fill_and_hotspots(&rkey) else {
            continue;
        };

        let mut counted_runs: HashSet<String> = HashSet::new();
        let mut active_writes: usize = 0;
        let mut active_infra_docs: usize = 0;
        let mut active_files: Vec<String> = Vec::new();

        if let Some(live_runs) = active_runs_by_repo.get(&rkey) {
            for (rid, _rdir, meta) in live_runs {
                if !counted_runs.insert(rid.clone()) {
                    continue;
                }
                active_writes += 1;
                active_files.extend(strings(&meta["files"]));
                let work_id = s(meta, "workId");
                let linked = items.iter().find(|w| {
                    (!work_id.is_empty() && w.id == work_id) || w.matches_run(rid)
                });
                if let Some(w) = linked {
                    if is_infra_or_docs(&w.class) {
                        active_infra_docs += 1;
                    }
                    active_files.extend(w.files.iter().cloned());
                }
            }
        }

        // Also account for active work items (or items already selected in this reconcile pass)
        // whose live run dir was not counted above (e.g. synthetic active items or freshly queued).
        for w in items {
            if w.owner.is_some() {
                continue;
            }
            let in_already_dispatched = already_dispatched_ids.contains(&w.id);
            let is_active_item = w.state == "active" || in_already_dispatched;
            if !is_active_item {
                continue;
            }
            let item_rkey = if in_already_dispatched {
                let target_repo = resolve_auto_dispatch_repo(w, items, state);
                let eff_repo = if !target_repo.is_empty() {
                    target_repo.as_str()
                } else {
                    w.repo.as_str()
                };
                canonical_repo_key(eff_repo)
            } else {
                canonical_repo_key(&w.repo)
            };
            if item_rkey != rkey {
                continue;
            }
            if w.runs.iter().any(|r| counted_runs.contains(r)) {
                continue;
            }
            // If it has a live run and that live run is read-only, skip it!
            if let Some((_, rdir)) = latest_live_run_excluding(w, state, exclude_run) {
                let meta = json(rdir.join("meta.json"));
                if s(&meta, "mode") == "read-only" {
                    continue;
                }
            } else if w
                .auto_dispatch
                .as_ref()
                .is_some_and(|ad| is_readonly_start_args(&ad.start_args))
            {
                continue;
            }
            active_writes += 1;
            if is_infra_or_docs(&w.class) {
                active_infra_docs += 1;
            }
            active_files.extend(w.files.iter().cloned());
        }

        if active_writes >= fill_cfg.target {
            continue;
        }

        let max_infra_docs =
            crate::fill::max_infra_docs_slots(fill_cfg.target, fill_cfg.max_infra_docs_share);
        let active_hotspots = crate::fill::active_hotspots_from_files(&active_files, &hotspots);

        let mut cands: Vec<(&WorkItem, u8, usize, i64)> = items
            .iter()
            .filter(|w| {
                if w.owner.is_some()
                    || w.state != "ready"
                    || w.brief.trim().is_empty()
                    || !WORK_CLASSES.contains(&w.class.as_str())
                    || already_dispatched_ids.contains(&w.id)
                    || !w.auto_dispatch.as_ref().is_some_and(|ad| {
                        ad.dispatched_run.is_empty() && !is_readonly_start_args(&ad.start_args)
                    })
                {
                    return false;
                }
                let target_repo = resolve_auto_dispatch_repo(w, items, state);
                let eff_repo = if !target_repo.is_empty() {
                    target_repo.as_str()
                } else {
                    w.repo.as_str()
                };
                canonical_repo_key(eff_repo) == rkey
            })
            .map(|w| {
                let prio = work_class_priority(&w.class);
                let out_deg = waiting_out_degree(&w.id, items);
                let ready_ts = parse_iso_or_date_epoch(&w.state_since)
                    .or_else(|| parse_iso_or_date_epoch(&w.created_at))
                    .unwrap_or(i64::MAX);
                (w, prio, out_deg, ready_ts)
            })
            .collect();

        // Sort: feat > unblock > infra > docs; then out-degree DESC; then ready time ASC; then id ASC.
        cands.sort_by(|a, b| {
            a.1.cmp(&b.1)
                .then_with(|| b.2.cmp(&a.2))
                .then_with(|| a.3.cmp(&b.3))
                .then_with(|| a.0.state_since.cmp(&b.0.state_since))
                .then_with(|| a.0.id.cmp(&b.0.id))
        });

        for (cand, _, _, _) in cands {
            if is_infra_or_docs(&cand.class) && active_infra_docs + 1 > max_infra_docs {
                continue;
            }
            if crate::fill::candidate_hits_active_hotspot(&cand.files, &active_hotspots) {
                continue;
            }
            out.push(FillCandidate {
                item: cand.clone(),
                active_writes,
            });
            break;
        }
    }
    out
}

#[cfg(test)]
pub(super) fn reconcile_all_locked(state: &Path, items: &mut [WorkItem]) -> ReconcileOutcome {
    reconcile_all_locked_full(state, items, None, None, true)
}

pub(super) fn is_adopted_scout_run(
    rid: &str,
    rdir: &Path,
    meta: &Value,
    sum: &Value,
    sibling_adopted_writer: Option<&str>,
) -> Option<String> {
    let explicit = s(meta, "scoutAdoptedBy").trim();
    if !explicit.is_empty() {
        return Some(explicit.to_string());
    }
    let sum_explicit = s(sum, "scoutAdoptedBy").trim();
    if !sum_explicit.is_empty() {
        return Some(sum_explicit.to_string());
    }
    if b(sum, "scoutAdopted") {
        return Some(String::new());
    }
    if let Some(w) = sibling_adopted_writer {
        return Some(w.to_string());
    }
    let mode = s(meta, "mode");
    let name = s(meta, "name");
    let looks_like_two_step_scout = mode == "read-only"
        && (b(meta, "scoutForWrite") || name.starts_with("探路-"));
    if looks_like_two_step_scout
        && (!s(meta, "repliedAt").trim().is_empty()
            || (rdir.join(".delivered").exists() && !s(meta, "resultReadAt").trim().is_empty()))
    {
        return Some(String::new());
    }
    let _ = rid;
    None
}

fn find_sibling_reply_child_and_scout_writer(
    rid: &str,
    rdir: &Path,
) -> (Option<String>, Option<String>) {
    let Some(parent_dir) = rdir.parent() else {
        return (None, None);
    };
    let Ok(rd) = fs::read_dir(parent_dir) else {
        return (None, None);
    };
    let mut reply_child: Option<String> = None;
    let mut scout_writer: Option<String> = None;
    for ent in rd.flatten() {
        let p = ent.path();
        if p == rdir || !p.join("meta.json").is_file() {
            continue;
        }
        let m = json(p.join("meta.json"));
        let cand_id = events::run_id_for(&p, &m);
        if reply_child.is_none() && s(&m, "parent") == rid && !cand_id.is_empty() {
            reply_child = Some(cand_id.clone());
        }
        if scout_writer.is_none() {
            let sr = {
                let d = s(&m, "scoutRun");
                if !d.is_empty() {
                    d
                } else {
                    s(&m["scout"], "run")
                }
            };
            if sr == rid && !cand_id.is_empty() {
                // Writer adopted the map unless it is still blocked on un-replied scoutQuestion.
                let unanswered_scout_q =
                    b(&m, "scoutQuestion") && s(&m, "repliedAt").trim().is_empty();
                let map_accepted = s(&m["scout"], "status") == "accepted" || !unanswered_scout_q;
                if map_accepted && !unanswered_scout_q {
                    scout_writer = Some(cand_id);
                }
            }
        }
        if reply_child.is_some() && scout_writer.is_some() {
            break;
        }
    }
    (reply_child, scout_writer)
}

pub(super) fn reconcile_all_locked_with_prefetch(
    state: &Path,
    items: &mut [WorkItem],
    exclude_run: Option<&str>,
    prefetch: Option<&ReconcilePrefetch>,
) -> ReconcileOutcome {
    reconcile_all_locked_full(state, items, exclude_run, prefetch, true)
}

pub(super) fn reconcile_all_locked_full(
    state: &Path,
    items: &mut [WorkItem],
    exclude_run: Option<&str>,
    prefetch: Option<&ReconcilePrefetch>,
    compute_fill: bool,
) -> ReconcileOutcome {
    reconcile_all_locked_full_at(
        state,
        items,
        exclude_run,
        prefetch,
        compute_fill,
        epoch() as i64,
    )
}

pub(super) fn reconcile_all_locked_full_at(
    state: &Path,
    items: &mut [WorkItem],
    exclude_run: Option<&str>,
    prefetch: Option<&ReconcilePrefetch>,
    compute_fill: bool,
    now_epoch: i64,
) -> ReconcileOutcome {
    let now_iso = format_epoch(now_epoch, false, "%Y-%m-%dT%H:%M:%SZ");
    let verify_stale_secs = std::env::var("DELEGATE_WORK_STALE_VERIFY_HOURS")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| *v > 0.0)
        .unwrap_or(DEFAULT_STALE_VERIFY_HOURS)
        * 3600.0;
    let ready_stale_secs = std::env::var("DELEGATE_WORK_STALE_READY_HOURS")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| *v > 0.0)
        .unwrap_or(DEFAULT_STALE_READY_HOURS)
        * 3600.0;
    let cooldown_secs = std::env::var("DELEGATE_WORK_REMIND_COOLDOWN_HOURS")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| *v > 0.0)
        .unwrap_or(DEFAULT_REMIND_COOLDOWN_HOURS)
        * 3600.0;

    let mut out = ReconcileOutcome {
        changed: false,
        unlocked_ready: Vec::new(),
        to_auto_dispatch: Vec::new(),
        to_fill_dispatch: Vec::new(),
        defer_expired: Vec::new(),
        stale_items: Vec::new(),
    };

    for _pass in 0..4 {
        let mut any_auto_closed = false;
        let snapshot: Vec<WorkItem> = items.to_vec();

        for item in items.iter_mut() {
            if item.state == "done" {
                continue;
            }

            // 0. Check expired claims (re-surface as reminder; never a hard cap).
            if !item.claim_note.is_empty() && !item.claim_until.is_empty() {
                if let Some(until_ts) = parse_iso_or_date_epoch(&item.claim_until) {
                    if now_epoch >= until_ts {
                        item.clear_claim();
                        item.updated_at = now_iso.clone();
                        out.changed = true;
                    }
                }
            }
            if !item.run_claims.is_empty() {
                let before = item.run_claims.len();
                item.run_claims.retain(|_, rc| rc.is_active(now_epoch));
                if item.run_claims.len() != before {
                    item.updated_at = now_iso.clone();
                    out.changed = true;
                }
            }

            // 1. Check deferred expiry first
            if item.state == "deferred" {
                if let Some(until_ts) = parse_iso_or_date_epoch(&item.defer_until) {
                    if now_epoch < until_ts {
                        continue;
                    }
                    // Expired!
                    item.defer_until.clear();
                    out.defer_expired.push(item.clone());
                    out.changed = true;
                } else if !item.defer_until.is_empty() {
                    continue;
                }
            }

            // 2. Inspect latest live (uncleaned) run, if any.
            let mut live_state: Option<String> = None;
            let mut live_zero_change_delivered = false;
            let mut auto_closed_this_item = false;
            if let Some((live_rid, rdir)) = latest_live_run_excluding(item, state, exclude_run) {
                let st = runs::state(&rdir);
                let meta = json(rdir.join("meta.json"));
                let sum = json(rdir.join("summary.json"));
                if runs::active(&st) {
                    if rdir.join("stall-warning.json").is_file() {
                        live_state = Some("attention".into());
                    } else {
                        live_state = Some("active".into());
                    }
                } else {
                    let (sibling_child, sibling_scout_writer) =
                        find_sibling_reply_child_and_scout_writer(&live_rid, &rdir);
                    let adopted_writer = is_adopted_scout_run(
                        &live_rid,
                        &rdir,
                        &meta,
                        &sum,
                        sibling_scout_writer.as_deref(),
                    );
                    let replied_by = {
                        let rb = ["repliedBy", "continuedBy", "supersededBy"]
                            .into_iter()
                            .map(|k| s(&meta, k).trim())
                            .find(|v| !v.is_empty());
                        if let Some(rb) = rb {
                            Some(rb.to_string())
                        } else {
                            sibling_child
                        }
                    };
                    let is_replied = !s(&meta, "repliedAt").trim().is_empty() || replied_by.is_some();
                    let conflict_markers = run_conflict_markers_from_summary(&sum);
                    let has_conflict_markers = !conflict_markers.is_empty();
                    let is_applied = !is_replied
                        && !has_conflict_markers
                        && !is_applied_marker_superseded(&rdir)
                        && (rdir.join(".applied").exists() || rdir.join(".applied-cleaned").exists());

                    if let Some(writer_id) = adopted_writer {
                        if item.owner.is_none()
                            && !item.has_open_closure()
                            && item.active_claim(now_epoch).is_none()
                        {
                            item.closed_kind = "auto".into();
                            item.close_evidence = if writer_id.is_empty() {
                                "地图已采用".into()
                            } else {
                                format!("地图已采用（{writer_id}）")
                            };
                            item.defer_streak = 0;
                            item.clear_all_claims();
                            item.set_state("done", &now_iso);
                            any_auto_closed = true;
                            auto_closed_this_item = true;
                            out.changed = true;
                        }
                    } else if is_replied
                        && item.origin == "materialize"
                        && item.owner.is_none()
                        && !item.has_open_closure()
                        && item.active_claim(now_epoch).is_none()
                    {
                        item.closed_kind = "auto".into();
                        item.close_evidence = match replied_by {
                            Some(cid) if !cid.is_empty() => format!("replied -> {cid}"),
                            _ => format!("replied {live_rid}"),
                        };
                        item.defer_streak = 0;
                        item.clear_all_claims();
                        item.set_state("done", &now_iso);
                        any_auto_closed = true;
                        auto_closed_this_item = true;
                        out.changed = true;
                    } else {
                        let is_question = b(&sum, "question") && !is_replied;
                        let review_verdict = {
                            let rf = json(rdir.join("review.json"));
                            if rf.is_object() {
                                s(&rf, "verdict").to_string()
                            } else {
                                s(&sum["review"], "verdict").to_string()
                            }
                        };
                        if !is_replied && has_conflict_markers {
                            if item.applied {
                                item.applied = false;
                                out.changed = true;
                            }
                            if item.apply_conflicts != conflict_markers {
                                item.apply_conflicts = conflict_markers;
                                out.changed = true;
                            }
                            live_state = Some("attention".into());
                        } else if is_question
                            || b(&sum, "policyRefused")
                            || review_verdict == "NEEDS_CONTROLLER"
                            || matches!(
                                st.as_str(),
                                "rejected" | "failed" | "launch_failed" | "malformed" | "timeout" | "stalled" | "killed" | "crashed"
                            )
                        {
                            if !is_applied && !is_replied {
                                live_state = Some("attention".into());
                            }
                        } else if st == "blocked_mainline" && !is_applied {
                            live_state = Some("blocked".into());
                        } else if st == "delivered" && !is_applied && !is_replied && s(&meta, "mode") == "write" {
                            if delivered_pending_files(&rdir, &meta, &sum) > 0 {
                                live_state = Some("attention".into());
                            } else {
                                // Zero-change delivery needs no merge; let wait_on take precedence,
                                // otherwise show as 已收取 in verify.
                                live_zero_change_delivered = true;
                            }
                        } else if st == "answered"
                            && !is_replied
                            && !rdir.join(".delivered").exists()
                            && s(&meta, "resultReadAt").is_empty()
                        {
                            live_state = Some("attention".into());
                        } else if is_applied {
                            if !item.applied {
                                item.applied = true;
                                any_auto_closed = true;
                                out.changed = true;
                            }
                            if !item.apply_conflicts.is_empty() {
                                item.apply_conflicts.clear();
                                out.changed = true;
                            }
                        }
                    }
                }
            } else if item.origin == "materialize"
                && item.cleaned
                && item.apply_conflicts.is_empty()
                && item.owner.is_none()
                && !item.has_open_closure()
                && item.wait_on.is_empty()
                && item.active_claim(now_epoch).is_none()
            {
                let rid_label = item.latest_run_id().unwrap_or(&item.id).to_string();
                item.closed_kind = "auto".into();
                item.close_evidence = format!("cleaned {rid_label}");
                item.defer_streak = 0;
                item.clear_all_claims();
                item.set_state("done", &now_iso);
                any_auto_closed = true;
                auto_closed_this_item = true;
                out.changed = true;
            }

            if auto_closed_this_item {
                continue;
            }

            if live_state.is_none() && !item.apply_conflicts.is_empty() {
                live_state = Some("attention".into());
            }

            if let Some(target_st) = live_state {
                if item.set_state(&target_st, &now_iso) {
                    out.changed = true;
                }
                continue;
            }

            // 3. Evaluate `wait_on` conditions
            if !item.wait_on.is_empty() {
                let evals: Vec<CondEval> = item
                    .wait_on
                    .iter()
                    .map(|c| {
                        evaluate_condition_with_prefetch(c, item, &snapshot, state, now_epoch, prefetch)
                    })
                    .collect();
                let all_ok = evals.iter().all(|e| e.satisfied);
                if !all_ok {
                    if item.set_state("blocked", &now_iso) {
                        out.changed = true;
                    }
                    continue;
                }
                // All `wait_on` satisfied!
                if item.state == "blocked" {
                    if let Some(ow) = &item.owner {
                        let target_st = if ow.kind == "direction" {
                            "active"
                        } else {
                            "attention"
                        };
                        if item.set_state(target_st, &now_iso) {
                            out.changed = true;
                        }
                        out.unlocked_ready.push(item.clone());
                    } else if item.applied && item.apply_conflicts.is_empty() {
                        if item.set_state("verify", &now_iso) {
                            out.changed = true;
                        }
                    } else if item
                        .auto_dispatch
                        .as_ref()
                        .is_some_and(|ad| ad.dispatched_run.is_empty())
                    {
                        if item.set_state("ready", &now_iso) {
                            out.changed = true;
                        }
                        let target_repo = resolve_auto_dispatch_repo(item, &snapshot, state);
                        let fill_repo = if !target_repo.is_empty() {
                            target_repo.as_str()
                        } else {
                            item.repo.as_str()
                        };
                        if compute_fill
                            && WORK_CLASSES.contains(&item.class.as_str())
                            && load_repo_fill_and_hotspots(fill_repo).is_some()
                        {
                            out.unlocked_ready.push(item.clone());
                        } else {
                            out.to_auto_dispatch.push(item.clone());
                        }
                    } else if item.enters_verify_without_runs() {
                        if item.set_state("verify", &now_iso) {
                            out.changed = true;
                        }
                        out.unlocked_ready.push(item.clone());
                    } else {
                        if item.set_state("ready", &now_iso) {
                            out.changed = true;
                        }
                        out.unlocked_ready.push(item.clone());
                    }
                    continue;
                }
            }

            // 4. If item fell out of deferred or active without an active/attention run:
            if let Some(ow) = &item.owner {
                if item.state == "deferred" {
                    let target_st = if ow.kind == "direction" {
                        "active"
                    } else {
                        "attention"
                    };
                    if item.set_state(target_st, &now_iso) {
                        out.changed = true;
                    }
                }
                continue;
            }
            if matches!(item.state.as_str(), "deferred" | "active" | "attention") {
                let next_st = if live_zero_change_delivered
                    || item.enters_verify_without_runs()
                    || (item.applied && item.apply_conflicts.is_empty())
                    || (item.has_open_closure()
                        && (item.cleaned || !item.runs.is_empty()))
                {
                    "verify"
                } else {
                    "ready"
                };
                if item.set_state(next_st, &now_iso) {
                    out.changed = true;
                }
            } else if item.state == "ready" && item.applied && item.apply_conflicts.is_empty() {
                item.state = "verify".to_string();
                item.updated_at = now_iso.clone();
                if item.state_since.is_empty() {
                    item.state_since = now_iso.clone();
                }
                out.changed = true;
            } else if item.state == "ready"
                && item.enters_verify_without_runs()
                && item.set_state("verify", &now_iso)
            {
                out.changed = true;
            }

            // 4b. Auto-close `verify` items when all `verify_on` conditions are satisfied
            // and no other structural closure blockers remain.
            // Items in `verify` without `verify_on` never auto-close here.
            if item.state == "verify"
                && !item.verify_on.is_empty()
                && !item.needs_verify
                && item.artifacts.is_empty()
                && item.pending_followups() == 0
                && item.owner.is_none()
            {
                let evals: Vec<CondEval> = item
                    .verify_on
                    .iter()
                    .map(|c| {
                        evaluate_condition_with_prefetch(c, item, &snapshot, state, now_epoch, prefetch)
                    })
                    .collect();
                if evals.iter().all(|e| e.satisfied) {
                    let evidence = evals
                        .iter()
                        .map(|e| format!("{}={}", e.raw, e.detail))
                        .collect::<Vec<_>>()
                        .join("；");
                    item.closed_kind = "auto".into();
                    item.close_evidence = evidence;
                    item.defer_streak = 0;
                    item.set_state("done", &now_iso);
                    out.changed = true;
                    any_auto_closed = true;
                    continue;
                }
            }

            // 5. Stale reminder check (default 4h verify / 8h ready, 6h cooldown per item)
            if matches!(item.state.as_str(), "verify" | "ready") {
                let threshold = if item.state == "verify" {
                    verify_stale_secs
                } else {
                    ready_stale_secs
                };
                if let Some(since_ts) = parse_iso_or_date_epoch(&item.state_since) {
                    let elapsed = (now_epoch - since_ts) as f64;
                    if elapsed >= threshold {
                        let cooled = item.last_reminded_at.is_empty()
                            || parse_iso_or_date_epoch(&item.last_reminded_at)
                                .is_none_or(|t| (now_epoch - t) as f64 >= cooldown_secs);
                        if cooled {
                            let hours = (elapsed / 3600.0).floor() as i64;
                            let reason = if item.state == "verify" {
                                format!("待闭环停滞 {hours}h")
                            } else {
                                format!("就绪未派 {hours}h")
                            };
                            item.last_reminded_at = now_iso.clone();
                            item.updated_at = now_iso.clone();
                            out.changed = true;
                            out.stale_items.push((item.clone(), reason));
                        }
                    }
                }
            }
        }

        if !any_auto_closed {
            break;
        }
    }

    if compute_fill {
        let already: HashSet<String> = out
            .to_auto_dispatch
            .iter()
            .map(|w| w.id.clone())
            .collect();
        out.to_fill_dispatch = select_fill_candidates(state, items, exclude_run, &already);
    }

    out
}

pub(super) fn fill_claims_path(state: &Path) -> PathBuf {
    state.join("fill-claims.json")
}

pub(super) fn try_claim_fill_item(state: &Path, work_id: &str) -> bool {
    let Ok(_guard) = crate::locks::acquire_state(state) else {
        return false;
    };
    let items = load_raw(state);
    let Some(w) = items.iter().find(|w| w.id == work_id) else {
        return false;
    };
    if w.state != "ready"
        || !w
            .auto_dispatch
            .as_ref()
            .is_some_and(|ad| ad.dispatched_run.is_empty())
    {
        return false;
    }
    let path = fill_claims_path(state);
    let mut doc = json(&path);
    if !doc.is_object() {
        doc = json!({});
    }
    let now_ep = epoch() as i64;
    let map = doc.as_object_mut().unwrap();
    // Prune stale or dead-PID claims.
    map.retain(|_, v| {
        let pid = v["pid"].as_u64().unwrap_or(0);
        let at = v["epoch"].as_i64().unwrap_or(0);
        pid > 0
            && (now_ep - at) < 120
            && Path::new(&format!("/proc/{pid}")).exists()
    });
    if map.contains_key(work_id) {
        return false;
    }
    map.insert(
        work_id.to_string(),
        json!({"pid": std::process::id(), "epoch": now_ep}),
    );
    let _ = write_json(&path, &doc);
    true
}

pub(super) fn release_fill_claim(state: &Path, work_id: &str) {
    let Ok(_guard) = crate::locks::acquire_state(state) else {
        return;
    };
    let path = fill_claims_path(state);
    let mut doc = json(&path);
    if let Some(map) = doc.as_object_mut() {
        if map.remove(work_id).is_some() {
            let _ = write_json(&path, &doc);
        }
    }
}

