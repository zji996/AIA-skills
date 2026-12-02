use super::*;

/// Single-line tail ETA summary for `delegate wait` / `delegate wait --since` (design.md §4).
/// Lock-free and zero-token; returns `None` when nothing else is active and no open work DAG remains.
pub fn eta_hint_for_wait(settled_runs: &[PathBuf], extra_settled_ids: &[String], repo_hint: Option<&str>) -> Option<String> {
    let state = state_dir();
    let now_ts = epoch() as i64;
    let mut settled_ids: HashSet<String> = extra_settled_ids.iter().cloned().collect();
    for rdir in settled_runs {
        if let Some(fname) = rdir.file_name().and_then(|n| n.to_str()) {
            if !fname.is_empty() {
                settled_ids.insert(fname.to_string());
            }
        }
        let meta = json(rdir.join("meta.json"));
        let rid = events::run_id_for(rdir, &meta);
        if !rid.is_empty() {
            settled_ids.insert(rid);
        }
    }

    let mut active_runs: Vec<PathBuf> = Vec::new();
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();
    for rdir in runs::all_runs().into_iter().chain(crate::launch::machine_runs(&state)) {
        if seen_paths.insert(rdir.clone()) && runs::active(&runs::state(&rdir)) {
            let fname = rdir.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !settled_ids.contains(fname) {
                active_runs.push(rdir);
            }
        }
    }

    let items = if work_path(&state).is_file() {
        load_readonly_in(&state)
    } else {
        Vec::new()
    };
    let has_open_work = items.iter().any(|w| w.owner.is_none() && w.state != "done");
    if active_runs.is_empty() && !has_open_work {
        return None;
    }

    let model = crate::speed::load_or_refresh_eta_model_in(&state, now_ts, true);
    let ctx = crate::eta::LiveContext::capture(&state, now_ts, &active_runs);
    crate::eta::format_wait_tail_eta(&active_runs, &settled_ids, &items, repo_hint, &model, &ctx)
}

/// Timely tail hints for `delegate wait` / `wait --since` (1–4 lines, each with pointer,
/// plus a single tail ETA summary line when other runs or work chains remain).
pub fn hints_for_wait(settled_runs: &[PathBuf]) -> Vec<String> {
    let state = state_dir();
    if settled_runs.is_empty() {
        return Vec::new();
    }
    let repo_hint = settled_runs.first().and_then(|r| {
        let meta = json(r.join("meta.json"));
        let top = s(&meta, "top");
        if !top.is_empty() {
            Some(top.to_string())
        } else {
            let wd = s(&meta, "workdir");
            (!wd.is_empty()).then(|| wd.to_string())
        }
    });

    let mut hints = Vec::new();
    let now_epoch = epoch() as i64;
    if work_path(&state).is_file() {
        let items = load_readonly_in(&state);
        if !items.is_empty() {
            let mut seen_work = HashSet::new();
            let mut owner_gate_hints: Vec<String> = Vec::new();
            let mut seen_gates: HashSet<(String, String)> = HashSet::new();
            for run_dir in settled_runs {
                let meta = json(run_dir.join("meta.json"));
                let rid = events::run_id_for(run_dir, &meta);
                let wid = s(&meta, "workId");
                let chain_ids = run_chain_ids_from_dir(run_dir, &state);

                // 1. Owning work item (1 line, matching across the full parent chain)
                let mut owning_wids: HashSet<String> = HashSet::new();
                if !wid.is_empty() {
                    owning_wids.insert(wid.to_string());
                }
                if let Some(w) = items.iter().find(|w| {
                    (!wid.is_empty() && w.id == wid) || chain_ids.iter().any(|cid| w.matches_run(cid))
                }) {
                    owning_wids.insert(w.id.clone());
                    if seen_work.insert(w.id.clone()) {
                        let ptr = if !w.brief.is_empty() {
                            format!("卡片：delegate work show {} · 说明：{}", w.id, w.brief)
                        } else {
                            format!("卡片：delegate work show {}", w.id)
                        };
                        hints.push(format!(
                            "所属工作项：[{}] {}（{} · {}）",
                            w.id,
                            clip_chars(&w.title, 30),
                            w.state,
                            ptr
                        ));
                    }
                    if w.owner.is_none() && w.state != "done" {
                        let sole_q = if w.state == "verify" && !w.verify_on.is_empty() {
                            sole_open_owner_blocker(&w.verify_on, w, &items, &state, now_epoch)
                        } else if !w.wait_on.is_empty() {
                            sole_open_owner_blocker(&w.wait_on, w, &items, &state, now_epoch)
                        } else {
                            None
                        };
                        if let Some(q) = sole_q {
                            if seen_gates.insert((q.id.clone(), w.id.clone())) {
                                owner_gate_hints.push(format_sole_owner_gate_hint(q, &w.id));
                            }
                        }
                    }
                }

                // 2. Downstream blocked/ready items waiting on this run (or any ancestor in parent chain / owning work)
                let mut downstream_count = 0usize;
                for w in &items {
                    if w.state == "done" || owning_wids.contains(&w.id) || downstream_count >= 3 {
                        continue;
                    }
                    let waiting_applied = w.wait_on.iter().any(|c| {
                        c.strip_prefix("run_applied:")
                            .is_some_and(|r| chain_ids.iter().any(|cid| run_id_matches(cid, r)))
                            || c.strip_prefix("work_applied:")
                                .and_then(normalize_work_id)
                                .is_some_and(|u| owning_wids.contains(&u))
                            || c.strip_prefix("work_closed:")
                                .and_then(normalize_work_id)
                                .is_some_and(|u| owning_wids.contains(&u))
                    });
                    let waiting_delivered = w.wait_on.iter().any(|c| {
                        c.strip_prefix("run_delivered:")
                            .is_some_and(|r| chain_ids.iter().any(|cid| run_id_matches(cid, r)))
                    });
                    if !waiting_applied && !waiting_delivered {
                        continue;
                    }
                    if waiting_delivered && w.state == "blocked" {
                        if let Some(q) =
                            sole_open_owner_blocker(&w.wait_on, w, &items, &state, now_epoch)
                        {
                            if seen_gates.insert((q.id.clone(), w.id.clone())) {
                                owner_gate_hints.push(format_sole_owner_gate_hint(q, &w.id));
                            }
                        }
                    }
                    if !seen_work.insert(format!("down:{}", w.id)) {
                        continue;
                    }
                    downstream_count += 1;
                    if waiting_applied {
                        hints.push(format!(
                            "关联下游：[{}] {}（等 {} 合入后解锁 · 卡片：delegate work show {}）",
                            w.id,
                            clip_chars(&w.title, 28),
                            rid,
                            w.id
                        ));
                    } else if w.state == "ready" {
                        hints.push(format!(
                            "关联下游已就绪：[{}] {} → {}（卡片：delegate work show {}）",
                            w.id,
                            clip_chars(&w.title, 26),
                            ready_command_for(w),
                            w.id
                        ));
                    } else {
                        hints.push(format!(
                            "关联下游：[{}] {}（{} · 卡片：delegate work show {}）",
                            w.id,
                            clip_chars(&w.title, 28),
                            w.state,
                            w.id
                        ));
                    }
                }
            }
            if !owner_gate_hints.is_empty() {
                hints.truncate(3);
                if let Some(h) = owner_gate_hints.into_iter().next() {
                    hints.push(h);
                }
            } else {
                hints.truncate(4);
            }
        }
    }

    if let Some(eta_line) = eta_hint_for_wait(settled_runs, &[], repo_hint.as_deref()) {
        hints.push(eta_line);
    }
    hints
}

/// Timely tail hints for `delegate wait --since` based on returned events.
pub fn hints_for_events(evs: &[Value]) -> Vec<String> {
    let state = state_dir();
    if evs.is_empty() {
        return Vec::new();
    }
    let mut hints = Vec::new();
    let mut settled_ids: Vec<String> = Vec::new();
    for ev in evs {
        let kind = s(ev, "kind");
        let rid = s(ev, "run");
        if matches!(
            kind,
            "delivered" | "answered" | "rejected" | "failed" | "launch_failed" | "stopped" | "crashed" | "timeout" | "stalled"
        ) && !rid.is_empty()
        {
            settled_ids.push(rid.to_string());
        }
    }

    if work_path(&state).is_file() {
        let items = load_readonly_in(&state);
        if !items.is_empty() {
            let mut seen = HashSet::new();
            for ev in evs {
                let kind = s(ev, "kind");
                let rid = s(ev, "run");
                if matches!(kind, "work_ready" | "work_defer_expired" | "work_stale") {
                    let wid = s(&ev["payload"], "workId");
                    if let Some(w) = items.iter().find(|w| w.id == wid) {
                        if seen.insert(w.id.clone()) {
                            hints.push(format!(
                                "工作项 [{}] {}（{}）→ {}（卡片：delegate work show {}）",
                                w.id,
                                clip_chars(&w.title, 28),
                                w.state,
                                next_action_for(w, &items, &state),
                                w.id
                            ));
                        }
                    }
                    continue;
                }
                if !matches!(kind, "delivered" | "question" | "rejected" | "failed") || rid.is_empty() {
                    continue;
                }
                let repo_hint = {
                    let r = s(ev, "repo");
                    (!r.is_empty()).then_some(r)
                };
                let chain_ids = run_chain_ids_for_ref(rid, repo_hint, &state);
                let owning_wids: HashSet<String> = items
                    .iter()
                    .filter(|w| chain_ids.iter().any(|cid| w.matches_run(cid)))
                    .map(|w| w.id.clone())
                    .collect();
                for w in &items {
                    if w.state == "done" || owning_wids.contains(&w.id) {
                        continue;
                    }
                    let matches_down = w.wait_on.iter().any(|c| {
                        c.strip_prefix("run_applied:")
                            .is_some_and(|r| chain_ids.iter().any(|cid| run_id_matches(cid, r)))
                            || c.strip_prefix("work_applied:")
                                .and_then(normalize_work_id)
                                .is_some_and(|u| owning_wids.contains(&u))
                            || c.strip_prefix("work_closed:")
                                .and_then(normalize_work_id)
                                .is_some_and(|u| owning_wids.contains(&u))
                    });
                    if matches_down && seen.insert(format!("down:{}", w.id)) {
                        hints.push(format!(
                            "关联下游：[{}] {}（等 {} 合入后解锁 · 卡片：delegate work show {}）",
                            w.id,
                            clip_chars(&w.title, 28),
                            rid,
                            w.id
                        ));
                    }
                }
            }
            hints.truncate(4);
        }
    }

    if let Some(eta_line) = eta_hint_for_wait(&[], &settled_ids, None) {
        hints.push(eta_line);
    }
    hints
}

/// Timely tail hints for `delegate merge` output.
pub fn hints_for_merge(merge_run_id: &str, report: &Value) -> Vec<String> {
    let state = state_dir();
    if !work_path(&state).is_file() {
        return Vec::new();
    }
    let items = load_readonly_in(&state);
    if items.is_empty() {
        return Vec::new();
    }
    let merged_runs: Vec<String> = report["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|it| s(it, "status") == "MERGED")
        .map(|it| s(it, "run").to_string())
        .filter(|r| !r.is_empty())
        .collect();
    if merged_runs.is_empty() {
        return Vec::new();
    }
    let mut expanded_runs: Vec<String> = Vec::new();
    for mr in &merged_runs {
        for cid in run_chain_ids_for_ref(mr, None, &state) {
            if !expanded_runs.contains(&cid) {
                expanded_runs.push(cid);
            }
        }
    }
    let merged_wids: HashSet<String> = items
        .iter()
        .filter(|w| expanded_runs.iter().any(|cid| w.matches_run(cid)))
        .map(|w| w.id.clone())
        .collect();
    let report_path = s(report, "reportPath");
    let mut hints = Vec::new();
    let mut seen = HashSet::new();

    for w in &items {
        if w.state == "done" || merged_wids.contains(&w.id) {
            continue;
        }
        let unlocks = w.wait_on.iter().any(|c| {
            c.strip_prefix("run_applied:")
                .is_some_and(|r| expanded_runs.iter().any(|mr| run_id_matches(mr, r)))
                || c.strip_prefix("work_applied:")
                    .and_then(normalize_work_id)
                    .is_some_and(|u| merged_wids.contains(&u))
                || c.strip_prefix("work_closed:")
                    .and_then(normalize_work_id)
                    .is_some_and(|u| merged_wids.contains(&u))
        });
        if unlocks && seen.insert(w.id.clone()) {
            hints.push(format!(
                "合入后将解锁 [{}] {} → delegate apply --keep-commits {}（卡片：delegate work show {} · 报告：{}）",
                w.id,
                clip_chars(&w.title, 24),
                merge_run_id,
                w.id,
                report_path
            ));
        }
    }
    hints.truncate(3);
    hints
}

