use super::*;

/// When a work item (or direct run) is explicitly closed or dropped, mark every live non-archived
/// run associated with it as resolved (`workClosedAt` in `meta.json`, clearing any lingering
/// `question` flag in `summary.json`, marking `.delivered` and `resultReadAt`, and updating the
/// index) so `status`, TUI, and Stop hook stop nagging about resolved questions/items.
fn mark_work_closed_runs(
    state: &Path,
    item: &WorkItem,
    extra_rdir: Option<&Path>,
    now_iso: &str,
) {
    let empty_dirs = BTreeMap::new();
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    if let Some(d) = extra_rdir {
        if d.is_dir() && !crate::archive::is_record(d) && seen.insert(d.to_path_buf()) {
            dirs.push(d.to_path_buf());
        }
    }
    for rid in &item.runs {
        if let Some(d) = find_run_dir(rid, &empty_dirs, state) {
            if d.is_dir() && !crate::archive::is_record(&d) && seen.insert(d.clone()) {
                dirs.push(d);
            }
        }
    }
    for rdir in dirs {
        let meta_path = rdir.join("meta.json");
        if meta_path.is_file() {
            let mut meta = json(&meta_path);
            if let Some(obj) = meta.as_object_mut() {
                obj.insert("workClosedAt".into(), json!(now_iso));
                obj.insert("workClosedId".into(), json!(&item.id));
                if !item.closed_kind.is_empty() {
                    obj.insert("workClosedKind".into(), json!(&item.closed_kind));
                }
                let _ = write_json(&meta_path, &meta);
            }
        }
        let sum_path = rdir.join("summary.json");
        if sum_path.is_file() {
            let mut sum = json(&sum_path);
            if let Some(obj) = sum.as_object_mut() {
                if obj.remove("question").is_some() {
                    obj.insert("questionResolvedAt".into(), json!(now_iso));
                    let _ = write_json(&sum_path, &sum);
                }
            }
        }
        touch(rdir.join(".delivered"));
        crate::mark_result_read(&rdir);
        crate::index::upsert_run(&rdir);
    }
}

pub(super) fn close_cmd(args: &[String]) -> Res<i32> {
    let mut id_raw: Option<String> = None;
    let mut evidence: Option<String> = None;
    let mut json_mode = crate::output::json_enabled();

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let (key, inline) = a
            .split_once('=')
            .map_or((a.as_str(), None), |(k, v)| (k, Some(v)));
        match key {
            "--evidence" | "--reason" => {
                evidence = Some(match inline {
                    Some(v) => v.to_string(),
                    None => {
                        i += 1;
                        args.get(i)
                            .cloned()
                            .ok_or_else(|| format!("argument {key}: expected one argument"))?
                    }
                });
            }
            "--json" => json_mode = true,
            other if other.starts_with('-') => {
                return Err(unrecognized_arg(
                    a,
                    &["--evidence", "--reason", "--json"],
                    "delegate work close <Wxx|Qxx|Dxxx> --evidence \"<text>\" [--reason \"<text>\"] [--json]",
                ));
            }
            other => {
                if id_raw.is_none() {
                    id_raw = Some(other.to_string());
                } else if evidence.is_none() {
                    evidence = Some(other.to_string());
                } else {
                    return Err(format!("unexpected positional argument: {other}"));
                }
            }
        }
        i += 1;
    }

    let raw = id_raw.ok_or("usage: delegate work close <Wxx|run> [--evidence] \"<commit/测试/截图记录>\"")?;
    let ev = evidence
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            format!("work close requires --evidence \"<依据>\" (e.g. delegate work close {raw} --evidence \"<sha>, 验证已通过\")")
        })?;

    let state = state_dir();
    fs::create_dir_all(&state).map_err(|e| e.to_string())?;
    let now_iso = iso();
    let prefetch = prefetch_reconcile_for_state(&state, &[]);
    let mut closed_run_dir: Option<PathBuf> = None;
    let (closed_item, outcome) = {
        let _guard = crate::locks::acquire_state(&state).map_err(|e| e.to_string())?;
        let mut items = load_raw(&state);
        let _ = migrate_legacy_locked(&state, &mut items);
        let pos = if let Some(norm) = normalize_work_id(&raw) {
            items.iter().position(|w| w.id == norm).ok_or_else(|| {
                format!("work item '{norm}' not found (list with: delegate work --all)")
            })?
        } else {
            // Target is a run id, unique prefix, or `R:<ref>`.
            let run_needle = raw.strip_prefix("R:").unwrap_or(&raw).trim();
            match resolve_run_ref_checked(&raw, &state) {
                Ok(rdir) => {
                    let meta = json(rdir.join("meta.json"));
                    let rid = events::run_id_for(&rdir, &meta);
                    let repo = events::repo_for_meta(&meta);
                    closed_run_dir = Some(rdir.clone());
                    if let Some(p) = items
                        .iter()
                        .position(|w| w.state != "done" && w.matches_run(&rid))
                        .or_else(|| items.iter().position(|w| w.matches_run(&rid)))
                    {
                        p
                    } else {
                        let id = next_id_locked(&state, &items);
                        let (chain_name, _) = notes::chain_display_info(&rdir);
                        let mut w = WorkItem {
                            id,
                            title: chain_name,
                            repo: repo.clone(),
                            state: "done".into(),
                            created_at: now_iso.clone(),
                            updated_at: now_iso.clone(),
                            state_since: now_iso.clone(),
                            origin: "materialize".into(),
                            ..Default::default()
                        };
                        w.add_run(&rid, Some(&rdir), Some(&repo));
                        items.push(w);
                        items.len() - 1
                    }
                }
                Err(resolve_err) => {
                    // Fallback: match open work item whose run matches `run_needle` uniquely (e.g. already cleaned).
                    let matched: Vec<usize> = items
                        .iter()
                        .enumerate()
                        .filter(|(_, w)| {
                            w.state != "done"
                                && w.runs.iter().any(|r| {
                                    r == run_needle
                                        || r.starts_with(run_needle)
                                        || run_slug_part(r)
                                            .is_some_and(|sl| sl.starts_with(run_needle))
                                })
                        })
                        .map(|(idx, _)| idx)
                        .collect();
                    if matched.len() == 1 {
                        matched[0]
                    } else {
                        return Err(resolve_err);
                    }
                }
            }
        };
        items[pos].closed_kind = "closed".into();
        items[pos].close_evidence = ev;
        items[pos].apply_conflicts.clear();
        items[pos].defer_streak = 0;
        items[pos].clear_all_claims();
        items[pos].set_state("done", &now_iso);
        let snap = items[pos].clone();
        let _ = crate::owner_drop::ack_matched_for_work_locked(&state, &snap);
        let _ = crate::owner_drop::sync_locked(&state, &mut items, None);
        let rec = reconcile_all_locked_with_prefetch(&state, &mut items, None, Some(&prefetch));
        save_raw(&state, &items)?;
        (snap, rec)
    };

    mark_work_closed_runs(&state, &closed_item, closed_run_dir.as_deref(), &now_iso);

    let dispatched = emit_reconcile_events_and_dispatch(&state, &outcome);
    if !closed_item.runs.is_empty() {
        events::mark_runs_read(&closed_item.runs);
    }
    crate::hook::record_action("close", &closed_item.runs, Some(&closed_item.id), false);
    if json_mode {
        println!("{}", closed_item.to_json());
    } else {
        println!(
            "已关闭 [{}] {} · done（证据：{} · 卡片：delegate work show {}）",
            closed_item.id, closed_item.title, closed_item.close_evidence, closed_item.id
        );
        for w in outcome.unlocked_ready.iter().take(3) {
            println!(
                "已解锁 [{}] {} → {}（卡片：delegate work show {}）",
                w.id,
                clip_chars(&w.title, 28),
                ready_command_for(w),
                w.id
            );
        }
        for (w, res) in dispatched.iter().take(3) {
            if let Ok(new_run) = res {
                let repo_suffix = if !w.repo.is_empty() {
                    format!(" · 仓库 {}", short_repo_name(&w.repo))
                } else {
                    String::new()
                };
                println!(
                    "已自动派发 [{}] {} -> {}{}（卡片：delegate work show {}）",
                    w.id,
                    clip_chars(&w.title, 28),
                    new_run,
                    repo_suffix,
                    w.id
                );
            }
        }
    }
    Ok(0)
}

fn unmark_work_closed_runs(state: &Path, item: &WorkItem) {
    let empty_dirs = BTreeMap::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for rid in &item.runs {
        if let Some(rdir) = find_run_dir(rid, &empty_dirs, state) {
            if !rdir.is_dir() || crate::archive::is_record(&rdir) || !seen.insert(rdir.clone()) {
                continue;
            }
            let meta_path = rdir.join("meta.json");
            if meta_path.is_file() {
                let mut meta = json(&meta_path);
                if let Some(obj) = meta.as_object_mut() {
                    let mut touched = false;
                    for key in ["workClosedAt", "workClosedId", "workClosedKind"] {
                        if obj.remove(key).is_some() {
                            touched = true;
                        }
                    }
                    if touched {
                        let _ = write_json(&meta_path, &meta);
                        crate::index::upsert_run(&rdir);
                    }
                }
            }
        }
    }
}

pub(super) fn reopen_cmd(args: &[String]) -> Res<i32> {
    let mut id_raw: Option<String> = None;
    let mut reason: Option<String> = None;
    let mut json_mode = crate::output::json_enabled();

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let (key, inline) = a
            .split_once('=')
            .map_or((a.as_str(), None), |(k, v)| (k, Some(v)));
        match key {
            "--reason" => {
                reason = Some(match inline {
                    Some(v) => v.to_string(),
                    None => {
                        i += 1;
                        args.get(i)
                            .cloned()
                            .ok_or("argument --reason: expected one argument")?
                    }
                });
            }
            "--json" => json_mode = true,
            other if other.starts_with('-') => {
                return Err(unrecognized_arg(
                    a,
                    &["--reason", "--json"],
                    "delegate work reopen <Wxx|Qxx|Dxxx> --reason \"<text>\" [--json]",
                ));
            }
            other => {
                if id_raw.is_none() {
                    id_raw = Some(other.to_string());
                } else if reason.is_none() {
                    reason = Some(other.to_string());
                } else {
                    return Err(format!("unexpected positional argument: {other}"));
                }
            }
        }
        i += 1;
    }

    let raw = id_raw.ok_or("usage: delegate work reopen <Wxx> --reason \"<重开原因>\"")?;
    let norm = normalize_work_id(&raw)
        .ok_or_else(|| format!("invalid work id '{raw}' (expected W001...)"))?;
    let r = reason
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            format!("work reopen requires --reason \"<重开原因>\" (e.g. delegate work reopen {norm} --reason \"误关闭，实际未合入\")")
        })?;

    let state = state_dir();
    let now_iso = iso();
    let prefetch = prefetch_reconcile_for_state(&state, &[]);
    let (reopened_item, all_items, outcome) = {
        let _guard = crate::locks::acquire_state(&state).map_err(|e| e.to_string())?;
        let mut items = load_raw(&state);
        let _ = migrate_legacy_locked(&state, &mut items);
        let Some(pos) = items.iter().position(|w| w.id == norm) else {
            return Err(format!(
                "work item '{norm}' not found (list with: delegate work --all)"
            ));
        };
        if items[pos].state != "done" {
            return Err(format!(
                "work item '{norm}' is already open (state: {})",
                items[pos].state
            ));
        }
        let latest_live = latest_live_run(&items[pos], &state);
        let latest_has_conflicts = latest_live
            .as_ref()
            .is_some_and(|(_, rdir)| run_has_conflict_markers(rdir));
        if latest_has_conflicts {
            items[pos].applied = false;
        } else if let Some((_, ref rdir)) = latest_live {
            if !is_single_run_dir_applied(rdir) {
                items[pos].applied = false;
            }
        }
        if items[pos].origin == "materialize" {
            items[pos].origin.clear();
        }
        items[pos].closed_kind.clear();
        items[pos].close_evidence.clear();
        items[pos].close_reason.clear();
        items[pos].apply_conflicts.clear();
        items[pos].reopen_reason = r;
        items[pos].reopened_at = now_iso.clone();
        items[pos].defer_reason.clear();
        items[pos].defer_until.clear();
        items[pos].defer_streak = 0;
        items[pos].clear_all_claims();
        if !items[pos].verify_on.is_empty() {
            items[pos].needs_verify = true;
        }
        let init_state = if let Some(ow) = &items[pos].owner {
            if ow.kind == "direction" {
                "active"
            } else {
                "attention"
            }
        } else if items[pos].applied {
            "verify"
        } else {
            "ready"
        };
        items[pos].set_state(init_state, &now_iso);
        let rec = reconcile_all_locked_with_prefetch(&state, &mut items, None, Some(&prefetch));
        let snap = items[pos].clone();
        let all_snap = items.clone();
        save_raw(&state, &items)?;
        (snap, all_snap, rec)
    };

    unmark_work_closed_runs(&state, &reopened_item);
    let _ = emit_reconcile_events_and_dispatch(&state, &outcome);
    if json_mode {
        println!("{}", reopened_item.to_json());
    } else {
        let focus = focus_for_item(&reopened_item, &all_items, &state, epoch() as i64);
        println!(
            "已重开 [{}] {} · {}（{} · 原因：{} · 卡片：delegate work show {}）",
            reopened_item.id,
            reopened_item.title,
            reopened_item.state,
            focus,
            reopened_item.reopen_reason,
            reopened_item.id
        );
    }
    Ok(0)
}

pub(super) fn drop_cmd(args: &[String]) -> Res<i32> {
    let mut id_raw: Option<String> = None;
    let mut reason: Option<String> = None;
    let mut json_mode = crate::output::json_enabled();

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let (key, inline) = a
            .split_once('=')
            .map_or((a.as_str(), None), |(k, v)| (k, Some(v)));
        match key {
            "--reason" => {
                reason = Some(match inline {
                    Some(v) => v.to_string(),
                    None => {
                        i += 1;
                        args.get(i)
                            .cloned()
                            .ok_or("argument --reason: expected one argument")?
                    }
                });
            }
            "--json" => json_mode = true,
            other if other.starts_with('-') => {
                return Err(unrecognized_arg(
                    a,
                    &["--reason", "--json"],
                    "delegate work drop <Wxx|Qxx|Dxxx> --reason \"<text>\" [--json]",
                ));
            }
            other => {
                if id_raw.is_none() {
                    id_raw = Some(other.to_string());
                } else {
                    return Err(format!("unexpected positional argument: {other}"));
                }
            }
        }
        i += 1;
    }

    let raw = id_raw.ok_or("usage: delegate work drop <Wxx> --reason \"<放弃理由>\"")?;
    let norm = normalize_work_id(&raw)
        .ok_or_else(|| format!("invalid work id '{raw}' (expected W001...)"))?;
    let r = reason
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            format!("work drop requires --reason \"<放弃理由>\" (e.g. delegate work drop {norm} --reason \"方向已取消\")")
        })?;

    let state = state_dir();
    let now_iso = iso();
    let (dropped_item, dependents) = {
        let _guard = crate::locks::acquire_state(&state).map_err(|e| e.to_string())?;
        let mut items = load_raw(&state);
        let _ = migrate_legacy_locked(&state, &mut items);
        let Some(pos) = items.iter().position(|w| w.id == norm) else {
            return Err(format!(
                "work item '{norm}' not found (list with: delegate work --all)"
            ));
        };
        items[pos].closed_kind = "dropped".into();
        items[pos].close_reason = r;
        items[pos].apply_conflicts.clear();
        items[pos].defer_streak = 0;
        items[pos].clear_all_claims();
        items[pos].set_state("done", &now_iso);
        let snap = items[pos].clone();
        let _ = crate::owner_drop::ack_matched_for_work_locked(&state, &snap);
        let _ = crate::owner_drop::sync_locked(&state, &mut items, None);
        let deps: Vec<String> = items
            .iter()
            .filter(|w| {
                w.state != "done"
                    && w.wait_on.iter().any(|c| {
                        c == &format!("work_closed:{norm}")
                            || c == &format!("work_applied:{norm}")
                            || c.strip_prefix("owner:")
                                .and_then(normalize_work_id)
                                .as_deref()
                                == Some(norm.as_str())
                    })
            })
            .map(|w| w.id.clone())
            .collect();
        save_raw(&state, &items)?;
        (snap, deps)
    };

    mark_work_closed_runs(&state, &dropped_item, None, &now_iso);
    if !dropped_item.runs.is_empty() {
        events::mark_runs_read(&dropped_item.runs);
        crate::gc::spawn_worker();
    }
    if json_mode {
        println!("{}", dropped_item.to_json());
    } else {
        println!(
            "已放弃 [{}] {} · done/dropped（理由：{} · 卡片：delegate work show {}）",
            dropped_item.id, dropped_item.title, dropped_item.close_reason, dropped_item.id
        );
        if !dependents.is_empty() {
            println!(
                "提示：以下工作项依赖 {norm}，不会自动解锁，请人工确认：{}",
                dependents.join("、")
            );
        }
    }
    Ok(0)
}

pub(super) fn defer_cmd(args: &[String]) -> Res<i32> {
    let mut target_raw: Option<String> = None;
    let mut reason: Option<String> = None;
    let mut until_raw: Option<String> = None;
    let mut json_mode = crate::output::json_enabled();

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let (key, inline) = a
            .split_once('=')
            .map_or((a.as_str(), None), |(k, v)| (k, Some(v)));
        match key {
            "--reason" => {
                reason = Some(match inline {
                    Some(v) => v.to_string(),
                    None => {
                        i += 1;
                        args.get(i)
                            .cloned()
                            .ok_or("argument --reason: expected one argument")?
                    }
                });
            }
            "--until" => {
                until_raw = Some(match inline {
                    Some(v) => v.to_string(),
                    None => {
                        i += 1;
                        args.get(i)
                            .cloned()
                            .ok_or("argument --until: expected one argument")?
                    }
                });
            }
            "--json" => json_mode = true,
            other if other.starts_with('-') => {
                return Err(unrecognized_arg(
                    a,
                    &["--reason", "--until", "--json"],
                    "delegate work defer <Wxx|Qxx|Dxxx|run> --reason \"<text>\" --until <4h|24h|YYYY-MM-DD|ISO> [--json]",
                ));
            }
            other => {
                if target_raw.is_none() {
                    target_raw = Some(other.to_string());
                } else {
                    return Err(format!("unexpected positional argument: {other}"));
                }
            }
        }
        i += 1;
    }

    let raw = target_raw
        .ok_or("usage: delegate work defer <Wxx|run> --reason \"<暂缓原因>\" --until <4h|24h|YYYY-MM-DD|ISO>")?;
    let r = reason
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            format!("work defer requires --reason \"<原因>\" (e.g. delegate work defer {raw} --reason \"等上游窗口\" --until 4h)")
        })?;
    let u = until_raw
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            format!("work defer requires --until <4h|24h|YYYY-MM-DD|ISO> (e.g. delegate work defer {raw} --reason \"等上游窗口\" --until 4h)")
        })?;
    let now_epoch = epoch() as i64;
    let until_iso = parse_time_spec(&u, now_epoch)?;

    let state = state_dir();
    fs::create_dir_all(&state).map_err(|e| e.to_string())?;
    let now_iso = iso();

    let raw_reason = r.clone();
    let (deferred_item, deferred_run_only, has_open_owner_wait, open_repo_owners): (
        WorkItem,
        Option<String>,
        bool,
        Vec<(String, String)>,
    ) = {
        let _guard = crate::locks::acquire_state(&state).map_err(|e| e.to_string())?;
        let mut items = load_raw(&state);
        let _ = migrate_legacy_locked(&state, &mut items);
        let _ = crate::owner_drop::sync_locked(&state, &mut items, None);

        let (snap, run_only_rid) = if let Some(norm) = normalize_work_id(&raw) {
            let pos = items.iter().position(|w| w.id == norm).ok_or_else(|| {
                format!("work item '{norm}' not found (list with: delegate work --all)")
            })?;
            items[pos].defer_reason = r;
            items[pos].defer_until = until_iso;
            items[pos].defer_streak = items[pos].defer_streak.saturating_add(1);
            items[pos].clear_all_claims();
            if let Some(ow) = items[pos].owner.as_mut() {
                ow.last_drop_hint.clear();
            }
            items[pos].set_state("deferred", &now_iso);
            let snap = items[pos].clone();
            save_raw(&state, &items)?;
            (snap, None)
        } else {
            // Target is a run id/name/unique prefix (optionally `R:` prefixed).
            let rdir = resolve_run_ref_checked(&raw, &state)?;
            let meta = json(rdir.join("meta.json"));
            let rid = events::run_id_for(&rdir, &meta);
            let repo = events::repo_for_meta(&meta);
            if let Some(pos) = items
                .iter()
                .position(|w| w.state != "done" && w.matches_run(&rid))
                .or_else(|| items.iter().position(|w| w.matches_run(&rid)))
            {
                let run_only = items[pos].runs.len() > 1 || items[pos].origin != "materialize";
                if run_only {
                    // Defer ONLY this run's unmerged reminder; leave the work item's state untouched.
                    items[pos].clear_claims_for_run(&rid);
                    items[pos].run_defers.insert(
                        rid.clone(),
                        RunDeferral {
                            reason: r,
                            until: until_iso,
                            at: now_iso.clone(),
                        },
                    );
                    items[pos].updated_at = now_iso;
                    let snap = items[pos].clone();
                    save_raw(&state, &items)?;
                    (snap, Some(rid))
                } else {
                    items[pos].defer_reason = r;
                    items[pos].defer_until = until_iso;
                    items[pos].defer_streak = items[pos].defer_streak.saturating_add(1);
                    items[pos].clear_all_claims();
                    items[pos].set_state("deferred", &now_iso);
                    let snap = items[pos].clone();
                    save_raw(&state, &items)?;
                    (snap, None)
                }
            } else {
                let id = next_id_locked(&state, &items);
                let (chain_name, _) = notes::chain_display_info(&rdir);
                let mut w = WorkItem {
                    id,
                    title: chain_name,
                    repo: repo.clone(),
                    state: "deferred".into(),
                    created_at: now_iso.clone(),
                    updated_at: now_iso.clone(),
                    state_since: now_iso.clone(),
                    origin: "materialize".into(),
                    defer_reason: r,
                    defer_until: until_iso,
                    defer_streak: 1,
                    ..Default::default()
                };
                w.add_run(&rid, Some(&rdir), Some(&repo));
                let snap = w.clone();
                items.push(w);
                save_raw(&state, &items)?;
                (snap, None)
            }
        };

        let open_owners = open_owner_ids(&items);
        let has_owner_wait = item_has_open_owner_wait(&snap, &open_owners);
        let target_repo_key = canonical_repo_key(&snap.repo);
        let mut same_repo_owners: Vec<(&WorkItem, bool, i64)> = items
            .iter()
            .filter(|w| is_owner_pending_item(w))
            .filter(|w| {
                target_repo_key.is_empty() || canonical_repo_key(&w.repo) == target_repo_key
            })
            .map(|w| {
                let has_bl = !owner_blocking_ids(&w.id, &items).is_empty();
                let ws = owner_waiting_secs(w, now_epoch);
                (w, has_bl, ws)
            })
            .collect();
        same_repo_owners.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| b.2.cmp(&a.2))
                .then_with(|| a.0.id.cmp(&b.0.id))
        });
        let top_owners: Vec<(String, String)> = same_repo_owners
            .into_iter()
            .take(2)
            .map(|(w, _, _)| {
                let label = w
                    .owner
                    .as_ref()
                    .map(|o| o.ask.trim())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(w.title.as_str());
                (w.id.clone(), label.to_string())
            })
            .collect();
        (snap, run_only_rid, has_owner_wait, top_owners)
    };

    if deferred_item.owner.is_none()
        && !has_open_owner_wait
        && matches_owner_defer_keyword(&raw_reason)
    {
        if !open_repo_owners.is_empty() {
            let existing_hints: Vec<String> = open_repo_owners
                .iter()
                .map(|(qid, label)| {
                    format!(
                        "[{qid}] {} → delegate work wait {} --wait-owner {qid}",
                        clip_chars(label, 24),
                        deferred_item.id
                    )
                })
                .collect();
            eprintln!(
                "提示：暂缓原因含所有者拍板语义；若在等所有者决定，优先关联既有项（{}），或新建：delegate work ask nod \"<问题>\" --rec \"…\" --if-undecided \"…\" --cost \"…\" --blocks {}",
                existing_hints.join("；"),
                deferred_item.id
            );
        } else {
            eprintln!(
                "提示：暂缓原因含所有者拍板语义；若在等所有者决定，建议登记所有者案头以免遗忘：delegate work ask nod \"<问题>\" --rec \"…\" --if-undecided \"…\" --cost \"…\" --blocks {}",
                deferred_item.id
            );
        }
    }

    if let Some(ref rid) = deferred_run_only {
        events::mark_runs_read(std::slice::from_ref(rid));
        crate::hook::record_action("defer", std::slice::from_ref(rid), Some(&deferred_item.id), false);
    } else {
        if !deferred_item.runs.is_empty() {
            events::mark_runs_read(&deferred_item.runs);
        }
        crate::hook::record_action("defer", &deferred_item.runs, Some(&deferred_item.id), false);
    }
    if json_mode {
        let mut out = deferred_item.to_json();
        if let Some(ref rid) = deferred_run_only {
            out["deferredRun"] = json!(rid);
            out["runOnly"] = json!(true);
        }
        println!("{out}");
    } else if let Some(ref rid) = deferred_run_only {
        let rdef = deferred_item.run_defers.get(rid);
        let until_str = rdef.map(|d| d.until.as_str()).unwrap_or("");
        let reason_str = rdef.map(|d| d.reason.as_str()).unwrap_or("");
        println!(
            "已暂缓 run {} 的待合入提醒至 {}（原因：{}；工作项 [{}] 状态保持 {} 不变，整项暂缓请用 delegate work defer {}）",
            rid,
            until_str,
            reason_str,
            deferred_item.id,
            deferred_item.state,
            deferred_item.id
        );
    } else {
        println!(
            "已暂缓 [{}] {} · deferred 至 {}（原因：{} · 卡片：delegate work show {}）",
            deferred_item.id,
            deferred_item.title,
            deferred_item.defer_until,
            deferred_item.defer_reason,
            deferred_item.id
        );
    }
    Ok(0)
}

pub(super) fn claim_cmd(args: &[String]) -> Res<i32> {
    let mut target_raw: Option<String> = None;
    let mut note: Option<String> = None;
    let mut until_raw: Option<String> = None;
    let mut json_mode = crate::output::json_enabled();

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let (key, inline) = a
            .split_once('=')
            .map_or((a.as_str(), None), |(k, v)| (k, Some(v)));
        match key {
            "--note" => {
                note = Some(match inline {
                    Some(v) => v.to_string(),
                    None => {
                        i += 1;
                        args.get(i)
                            .cloned()
                            .ok_or("argument --note: expected one argument")?
                    }
                });
            }
            "--until" => {
                until_raw = Some(match inline {
                    Some(v) => v.to_string(),
                    None => {
                        i += 1;
                        args.get(i)
                            .cloned()
                            .ok_or("argument --until: expected one argument")?
                    }
                });
            }
            "--json" => json_mode = true,
            other if other.starts_with('-') => {
                return Err(unrecognized_arg(
                    a,
                    &["--note", "--until", "--json"],
                    "delegate work claim <run|Wxx> --note \"<在做什么>\" [--until <2h|4h|ISO>] [--json]",
                ));
            }
            other => {
                if target_raw.is_none() {
                    target_raw = Some(other.to_string());
                } else {
                    return Err(format!("unexpected positional argument: {other}"));
                }
            }
        }
        i += 1;
    }

    let raw = target_raw
        .ok_or("usage: delegate work claim <run|Wxx> --note \"<在做什么>\" [--until <2h|4h|ISO>]")?;
    let note_text = note
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            format!("work claim requires --note \"<在做什么>\" (e.g. delegate work claim {raw} --note \"工作树里跑真实评测\")")
        })?;
    let until_spec = until_raw
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_CLAIM_UNTIL.to_string());
    let now_epoch = epoch() as i64;
    let until_iso = parse_time_spec(&until_spec, now_epoch)?;

    let state = state_dir();
    fs::create_dir_all(&state).map_err(|e| e.to_string())?;
    let now_iso = iso();

    let (claimed_item, claimed_run_only): (WorkItem, Option<String>) = {
        let _guard = crate::locks::acquire_state(&state).map_err(|e| e.to_string())?;
        let mut items = load_raw(&state);
        let _ = migrate_legacy_locked(&state, &mut items);
        let _ = crate::owner_drop::sync_locked(&state, &mut items, None);

        if let Some(norm) = normalize_work_id(&raw) {
            let pos = items.iter().position(|w| w.id == norm).ok_or_else(|| {
                format!("work item '{norm}' not found (list with: delegate work --all)")
            })?;
            if items[pos].state == "done" {
                return Err(format!("work item '{norm}' is already done"));
            }
            items[pos].claim_note = note_text;
            items[pos].claim_at = now_iso.clone();
            items[pos].claim_until = until_iso;
            if items[pos].state == "deferred" {
                items[pos].defer_until.clear();
            }
            items[pos].updated_at = now_iso;
            let snap = items[pos].clone();
            save_raw(&state, &items)?;
            (snap, None)
        } else {
            let rdir = resolve_run_ref_checked(&raw, &state)?;
            let meta = json(rdir.join("meta.json"));
            let rid = events::run_id_for(&rdir, &meta);
            let repo = events::repo_for_meta(&meta);
            if let Some(pos) = items
                .iter()
                .position(|w| w.state != "done" && w.matches_run(&rid))
            {
                let run_only = items[pos].runs.len() > 1 || items[pos].origin != "materialize";
                if run_only {
                    items[pos].run_defers.remove(&rid);
                    items[pos].run_claims.insert(
                        rid.clone(),
                        RunClaim {
                            note: note_text,
                            at: now_iso.clone(),
                            until: until_iso,
                        },
                    );
                    items[pos].updated_at = now_iso;
                    let snap = items[pos].clone();
                    save_raw(&state, &items)?;
                    (snap, Some(rid))
                } else {
                    items[pos].claim_note = note_text;
                    items[pos].claim_at = now_iso.clone();
                    items[pos].claim_until = until_iso;
                    if items[pos].state == "deferred" {
                        items[pos].defer_until.clear();
                    }
                    items[pos].updated_at = now_iso;
                    let snap = items[pos].clone();
                    save_raw(&state, &items)?;
                    (snap, None)
                }
            } else {
                let id = next_id_locked(&state, &items);
                let (chain_name, _) = notes::chain_display_info(&rdir);
                let mut w = WorkItem {
                    id,
                    title: chain_name,
                    repo: repo.clone(),
                    state: "attention".into(),
                    created_at: now_iso.clone(),
                    updated_at: now_iso.clone(),
                    state_since: now_iso.clone(),
                    origin: "materialize".into(),
                    claim_note: note_text,
                    claim_at: now_iso.clone(),
                    claim_until: until_iso,
                    ..Default::default()
                };
                w.add_run(&rid, Some(&rdir), Some(&repo));
                let snap = w.clone();
                items.push(w);
                save_raw(&state, &items)?;
                (snap, None)
            }
        }
    };

    if let Some(ref rid) = claimed_run_only {
        events::mark_runs_read(std::slice::from_ref(rid));
    } else if !claimed_item.runs.is_empty() {
        events::mark_runs_read(&claimed_item.runs);
    }

    if json_mode {
        let mut out = claimed_item.to_json();
        if let Some(ref rid) = claimed_run_only {
            out["claimedRun"] = json!(rid);
            out["runOnly"] = json!(true);
        }
        println!("{out}");
    } else if let Some(ref rid) = claimed_run_only {
        let rc = claimed_item.run_claims.get(rid);
        let label = rc
            .map(|c| active_claim_label(&c.note, &c.at, now_epoch))
            .unwrap_or_else(|| "主控处理中".into());
        let until_str = rc.map(|c| c.until.as_str()).unwrap_or("");
        println!(
            "已标记 run {} · {label}（提醒至 {until_str} · 释放：delegate work unclaim {rid}）",
            rid
        );
    } else {
        let label = active_claim_label(&claimed_item.claim_note, &claimed_item.claim_at, now_epoch);
        println!(
            "已标记 [{}] {} · {label}（提醒至 {} · 释放：delegate work unclaim {}）",
            claimed_item.id, claimed_item.title, claimed_item.claim_until, claimed_item.id
        );
    }
    Ok(0)
}

pub(super) fn unclaim_cmd(args: &[String]) -> Res<i32> {
    let mut target_raw: Option<String> = None;
    let mut json_mode = crate::output::json_enabled();

    for a in args {
        match a.as_str() {
            "--json" => json_mode = true,
            other if other.starts_with('-') => {
                return Err(unrecognized_arg(
                    a,
                    &["--json"],
                    "delegate work unclaim <run|Wxx> [--json]",
                ));
            }
            other => {
                if target_raw.is_none() {
                    target_raw = Some(other.to_string());
                } else {
                    return Err(format!("unexpected positional argument: {other}"));
                }
            }
        }
    }

    let raw = target_raw.ok_or("usage: delegate work unclaim <run|Wxx> [--json]")?;
    let state = state_dir();
    let now_iso = iso();
    let prefetch = prefetch_reconcile_for_state(&state, &[]);

    let (unclaimed_item, unclaimed_run, had_claim): (WorkItem, Option<String>, bool) = {
        let _guard = crate::locks::acquire_state(&state).map_err(|e| e.to_string())?;
        let mut items = load_raw(&state);
        let _ = migrate_legacy_locked(&state, &mut items);

        if let Some(norm) = normalize_work_id(&raw) {
            let pos = items.iter().position(|w| w.id == norm).ok_or_else(|| {
                format!("work item '{norm}' not found (list with: delegate work --all)")
            })?;
            let had = items[pos].clear_all_claims();
            if had {
                items[pos].updated_at = now_iso;
                let _ = reconcile_all_locked_with_prefetch(&state, &mut items, None, Some(&prefetch));
                save_raw(&state, &items)?;
            }
            (items[pos].clone(), None, had)
        } else {
            let run_ref = raw.strip_prefix("R:").unwrap_or(&raw).trim();
            let resolved_rid = resolve_run_ref_checked(&raw, &state)
                .ok()
                .map(|rdir| {
                    let meta = json(rdir.join("meta.json"));
                    events::run_id_for(&rdir, &meta)
                })
                .unwrap_or_else(|| run_ref.to_string());
            let pos = items
                .iter()
                .position(|w| {
                    w.run_claims.contains_key(&resolved_rid)
                        || w.matches_run(&resolved_rid)
                        || w.matches_run(run_ref)
                })
                .ok_or_else(|| {
                    format!("work item or claimed run '{raw}' not found (list with: delegate work --all)")
                })?;
            let had = items[pos].clear_claims_for_run(&resolved_rid)
                | items[pos].clear_claims_for_run(run_ref);
            if had {
                items[pos].updated_at = now_iso;
                let _ = reconcile_all_locked_with_prefetch(&state, &mut items, None, Some(&prefetch));
                save_raw(&state, &items)?;
            }
            (items[pos].clone(), Some(resolved_rid), had)
        }
    };

    if json_mode {
        let mut out = unclaimed_item.to_json();
        out["unclaimed"] = json!(had_claim);
        if let Some(ref rid) = unclaimed_run {
            out["unclaimedRun"] = json!(rid);
        }
        println!("{out}");
    } else if had_claim {
        if let Some(ref rid) = unclaimed_run {
            println!("已清除处理中标记：{}（[{}] · 状态：{}）", rid, unclaimed_item.id, unclaimed_item.state);
        } else {
            println!(
                "已清除处理中标记：[{}] {}（状态：{}）",
                unclaimed_item.id, unclaimed_item.title, unclaimed_item.state
            );
        }
    } else {
        println!("{} 当前未处于主控处理中", raw);
    }
    Ok(0)
}

pub(super) fn ack_drop_cmd(args: &[String]) -> Res<i32> {
    let mut paths: Vec<String> = Vec::new();
    let mut all_flag = false;
    let mut repo_arg: Option<String> = None;
    let mut json_mode = crate::output::json_enabled();

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let (key, inline) = a
            .split_once('=')
            .map_or((a.as_str(), None), |(k, v)| (k, Some(v)));
        match key {
            "--all" => all_flag = true,
            "--json" => json_mode = true,
            "--repo" => {
                let v = match inline {
                    Some(v) => v.to_string(),
                    None => {
                        i += 1;
                        args.get(i)
                            .cloned()
                            .ok_or("argument --repo: expected one argument")?
                    }
                };
                repo_arg = Some(v);
            }
            other if other.starts_with('-') => {
                return Err(unrecognized_arg(
                    a,
                    &["--all", "--repo", "--json"],
                    "delegate work ack-drop [<path>|--all] [--repo <目录>] [--json]",
                ));
            }
            other => paths.push(other.to_string()),
        }
        i += 1;
    }

    if !all_flag && paths.is_empty() {
        return Err("usage: delegate work ack-drop [<path>|--all] [--repo <目录>] [--json]".into());
    }

    let state = state_dir();
    fs::create_dir_all(&state).map_err(|e| format!("{}: {e}", state.display()))?;

    let (repo_path, acked_paths) = {
        let _guard = crate::locks::acquire_state(&state).map_err(|e| e.to_string())?;
        let mut items = load_raw(&state);
        let target_repo = if let Some(ref raw_r) = repo_arg {
            let p = PathBuf::from(raw_r);
            if p.exists() {
                let top = git_top_fast(&p).unwrap_or(p);
                fs::canonicalize(&top).unwrap_or(top)
            } else {
                // Allow matching by short repo name from seen state or work items.
                let seen = crate::owner_drop::SeenState::load(&state);
                seen.repos
                    .keys()
                    .find(|k| short_repo_name(k) == raw_r.as_str() || k.as_str() == raw_r.as_str())
                    .or_else(|| {
                        items
                            .iter()
                            .map(|w| &w.repo)
                            .find(|r| short_repo_name(r) == raw_r.as_str() || r.as_str() == raw_r.as_str())
                    })
                    .map(PathBuf::from)
                    .ok_or_else(|| format!("repository not found for --repo '{raw_r}'"))?
            }
        } else {
            let cur = current_repo_str();
            if cur.is_empty() {
                return Err("cannot determine current repository (pass --repo <目录>)".into());
            }
            PathBuf::from(cur)
        };
        let (acked, work_changed) = crate::owner_drop::ack_drop_locked(
            &state,
            &target_repo,
            &paths,
            all_flag,
            &mut items,
        )?;
        if work_changed {
            save_raw(&state, &items)?;
        }
        (target_repo, acked)
    };

    if json_mode {
        println!(
            "{}",
            json!({
                "repo": repo_path.to_string_lossy(),
                "acked": acked_paths,
                "all": all_flag,
            })
        );
    } else if acked_paths.is_empty() {
        println!(
            "交接目录无待确认新文件（{}）",
            short_repo_name(&repo_path.to_string_lossy())
        );
    } else {
        println!(
            "已确认交接目录投递（{}）：{}",
            short_repo_name(&repo_path.to_string_lossy()),
            acked_paths.join("、")
        );
    }
    Ok(0)
}

