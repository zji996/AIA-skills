use super::*;

fn canonicalize_best_effort(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|d| d.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = abs.as_path();
    while !cur.exists() {
        let Some(name) = cur.file_name() else {
            return abs;
        };
        tail.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            return abs;
        };
        cur = parent;
    }
    let mut base = fs::canonicalize(cur).unwrap_or_else(|_| cur.to_path_buf());
    for comp in tail.into_iter().rev() {
        base.push(comp);
    }
    base
}

fn path_is_inside_path(child: &Path, parent: &Path) -> bool {
    if child.as_os_str().is_empty() || parent.as_os_str().is_empty() {
        return false;
    }
    let c = canonicalize_best_effort(child);
    let p = canonicalize_best_effort(parent);
    c.starts_with(&p)
}

pub(super) fn path_is_inside(child: &str, parent: &str) -> bool {
    if child.trim().is_empty() || parent.trim().is_empty() {
        return false;
    }
    path_is_inside_path(Path::new(child.trim()), Path::new(parent.trim()))
}

pub(super) fn normalize_repo_arg(raw: &str) -> Res<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("--repo requires a non-empty directory path".into());
    }
    let pb = PathBuf::from(trimmed);
    if !pb.is_dir() {
        return Err(format!("--repo directory does not exist: {trimmed}"));
    }
    if let Some(top) = git_top(&pb) {
        return Ok(fs::canonicalize(&top)
            .unwrap_or(top)
            .to_string_lossy()
            .into_owned());
    }
    Ok(fs::canonicalize(&pb)
        .unwrap_or(pb)
        .to_string_lossy()
        .into_owned())
}

fn repo_from_run_meta(meta: &Value) -> Option<String> {
    let raw = {
        let src = crate::history::source_root_for_meta(meta);
        if !src.is_empty() {
            src
        } else {
            s(meta, "repo").trim().to_string()
        }
    };
    if raw.is_empty() {
        return None;
    }
    let pb = PathBuf::from(&raw);
    Some(
        fs::canonicalize(&pb)
            .unwrap_or(pb)
            .to_string_lossy()
            .into_owned(),
    )
}

fn repo_from_events_for_run(run_id: &str, state: &Path) -> Option<String> {
    let ev_path = state.join("events.jsonl");
    let f = OpenOptions::new().read(true).open(ev_path).ok()?;
    let mut best_applied: Option<String> = None;
    let mut best_any: Option<String> = None;
    for line in BufReader::new(f).lines().map_while(Result::ok) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if !run_id_matches(s(&v, "run"), run_id) {
            continue;
        }
        let repo_s = s(&v, "repo").trim();
        if repo_s.is_empty() {
            continue;
        }
        let pb = PathBuf::from(repo_s);
        let canon = fs::canonicalize(&pb)
            .unwrap_or(pb)
            .to_string_lossy()
            .into_owned();
        if s(&v, "kind") == "applied" {
            best_applied = Some(canon);
        } else {
            best_any = Some(canon);
        }
    }
    best_applied.or(best_any)
}

fn resolve_single_run_repo_nonlive(
    run_id: &str,
    state: &Path,
    repo_hint: Option<&str>,
) -> Option<String> {
    if let Some(arch) = find_archived_record(run_id) {
        let meta = json(arch.join("meta.json"));
        if let Some(r) = repo_from_run_meta(&meta) {
            return Some(r);
        }
    }
    if let Some(h) = folded_history_for_run(run_id, state, repo_hint) {
        if !h.source_root.trim().is_empty() {
            let pb = PathBuf::from(h.source_root.trim());
            return Some(
                fs::canonicalize(&pb)
                    .unwrap_or(pb)
                    .to_string_lossy()
                    .into_owned(),
            );
        }
    }
    repo_from_events_for_run(run_id, state)
}

fn resolve_run_repo(run_ref: &str, state: &Path, repo_hint: Option<&str>) -> Option<String> {
    let trimmed = run_ref.trim();
    if trimmed.is_empty() {
        return None;
    }
    match resolve_reply_chain_tail(trimmed, state, repo_hint) {
        ChainTailResolution::Live { dir, run_id, .. } => {
            let meta = json(dir.join("meta.json"));
            if let Some(r) = repo_from_run_meta(&meta) {
                return Some(r);
            }
            resolve_single_run_repo_nonlive(&run_id, state, repo_hint).or_else(|| {
                (run_id != trimmed)
                    .then(|| resolve_single_run_repo_nonlive(trimmed, state, repo_hint))
                    .flatten()
            })
        }
        ChainTailResolution::NonLive { run_id, .. } => {
            resolve_single_run_repo_nonlive(&run_id, state, repo_hint).or_else(|| {
                (run_id != trimmed)
                    .then(|| resolve_single_run_repo_nonlive(trimmed, state, repo_hint))
                    .flatten()
            })
        }
    }
}

fn resolve_after_applied_repo(
    item: &WorkItem,
    all_items: &[WorkItem],
    state: &Path,
) -> Option<String> {
    for cond in item.wait_on.iter().rev() {
        if let Some(wid) = cond.strip_prefix("work_applied:") {
            let norm = normalize_work_id(wid).unwrap_or_else(|| wid.to_string());
            let Some(w) = all_items.iter().find(|x| x.id == norm) else {
                continue;
            };
            let hint = (!w.repo.is_empty()).then_some(w.repo.as_str());
            if let Some(target_run) = replied_auto_close_target(w) {
                if let Some(r) = resolve_run_repo(&target_run, state, hint) {
                    return Some(r);
                }
            }
            for rid in w.runs.iter().rev() {
                if let Some(r) = resolve_run_repo(rid, state, hint) {
                    return Some(r);
                }
                if let Some(dir_s) = w.run_dirs.get(rid) {
                    let meta = json(Path::new(dir_s).join("meta.json"));
                    if let Some(r) = repo_from_run_meta(&meta) {
                        return Some(r);
                    }
                }
            }
            if !w.repo.trim().is_empty() {
                let pb = PathBuf::from(w.repo.trim());
                return Some(
                    fs::canonicalize(&pb)
                        .unwrap_or(pb)
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        } else if let Some(run_ref) = cond.strip_prefix("run_applied:") {
            let hint = (!item.repo.is_empty()).then_some(item.repo.as_str());
            if let Some(r) = resolve_run_repo(run_ref, state, hint) {
                return Some(r);
            }
        }
    }
    None
}

/// Resolve the target repository for auto-dispatching a work item.
/// Priority:
/// 1. Explicit work item repo (`work add/wait --repo DIR`)
/// 2. Predecessor run repo (`--after-applied RUN|Wxx` latest run)
/// 3. Registration repo (`item.repo`), with legacy fallback (`ad.repo` -> `ad.cwd`) when empty.
pub fn resolve_auto_dispatch_repo(
    item: &WorkItem,
    all_items: &[WorkItem],
    state: &Path,
) -> String {
    if item.repo_explicit && !item.repo.trim().is_empty() {
        let pb = PathBuf::from(item.repo.trim());
        return fs::canonicalize(&pb)
            .unwrap_or(pb)
            .to_string_lossy()
            .into_owned();
    }
    if let Some(pred_repo) = resolve_after_applied_repo(item, all_items, state) {
        return pred_repo;
    }
    if !item.repo.trim().is_empty() {
        let pb = PathBuf::from(item.repo.trim());
        return fs::canonicalize(&pb)
            .unwrap_or(pb)
            .to_string_lossy()
            .into_owned();
    }
    if let Some(ad) = &item.auto_dispatch {
        if !ad.repo.trim().is_empty() {
            let pb = PathBuf::from(ad.repo.trim());
            return fs::canonicalize(&pb)
                .unwrap_or(pb)
                .to_string_lossy()
                .into_owned();
        }
        if !ad.cwd.trim().is_empty() {
            let pb = PathBuf::from(ad.cwd.trim());
            let root = git_top(&pb).unwrap_or(pb);
            return fs::canonicalize(&root)
                .unwrap_or(root)
                .to_string_lossy()
                .into_owned();
        }
    }
    String::new()
}

fn other_registered_repos(state: &Path, current_repo: &Path) -> Vec<PathBuf> {
    let cur_canon = canonicalize_best_effort(current_repo);
    let mut out: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    seen.insert(cur_canon);

    let doc = json(state.join("repos.json"));
    if let Some(map) = doc["repos"].as_object() {
        for entry in map.values() {
            let repo_s = s(entry, "repo").trim();
            let runs_s = s(entry, "runs").trim();
            let rrepo = if !repo_s.is_empty() {
                PathBuf::from(repo_s)
            } else if !runs_s.is_empty() {
                let rdir = PathBuf::from(runs_s);
                rdir.parent()
                    .and_then(Path::parent)
                    .and_then(Path::parent)
                    .map(Path::to_path_buf)
                    .unwrap_or(rdir)
            } else {
                continue;
            };
            if !rrepo.is_dir() {
                continue;
            }
            let canon = fs::canonicalize(&rrepo).unwrap_or(rrepo);
            if seen.insert(canon.clone()) {
                out.push(canon);
            }
        }
    }
    // Longest path first so containment checks prefer nested repos over parents, then lexicographical.
    out.sort_by(|a, b| {
        b.as_os_str()
            .len()
            .cmp(&a.as_os_str().len())
            .then_with(|| a.cmp(b))
    });
    out
}

fn read_text_capped(path: &Path, max_bytes: usize) -> Option<String> {
    let f = fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    let mut limited = std::io::Read::take(f, max_bytes as u64);
    std::io::Read::read_to_end(&mut limited, &mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

pub(super) fn detect_cross_repo_add_warning(
    state: &Path,
    cur_repo: &str,
    work_id: &str,
    title: &str,
    done_when: &str,
    brief: &str,
    files: &[String],
) -> Option<String> {
    if cur_repo.trim().is_empty() {
        return None;
    }
    let cur_path = canonicalize_best_effort(Path::new(cur_repo));
    let other_repos = other_registered_repos(state, &cur_path);

    let brief_trimmed = brief.trim();
    let resolved_brief = if !brief_trimmed.is_empty() {
        let raw = PathBuf::from(brief_trimmed);
        let chosen = if raw.is_absolute() || raw.exists() {
            raw
        } else {
            let in_cur = cur_path.join(&raw);
            if in_cur.exists() {
                in_cur
            } else {
                raw
            }
        };
        Some(canonicalize_best_effort(&chosen))
    } else {
        None
    };

    // 1. `--brief` points into another repository (registered or another git repo).
    if let Some(ref babs) = resolved_brief {
        if !babs.starts_with(&cur_path) {
            let other_hit = other_repos
                .iter()
                .find(|r| babs.starts_with(r))
                .cloned()
                .or_else(|| {
                    let mut probe = if babs.is_dir() {
                        babs.as_path()
                    } else {
                        babs.parent()?
                    };
                    while !probe.exists() {
                        probe = probe.parent()?;
                    }
                    let top = git_top(probe)?;
                    let canon = fs::canonicalize(&top).unwrap_or(top);
                    (canon != cur_path).then_some(canon)
                });
            if let Some(target) = other_hit {
                let target_s = target.to_string_lossy().into_owned();
                return Some(format!(
                    "提示：--brief 位于仓库 {}（{}），而当前登记仓库是 {}；如需改仓库：delegate work wait {} --repo {}",
                    short_repo_name(&target_s),
                    target_s,
                    short_repo_name(cur_repo),
                    work_id,
                    shell_quote(&target_s),
                ));
            }
        }
    }

    // 2. All mentioned paths in title / done_when / brief / files are absent from cur_repo
    //    and exist together in a single other registered repo.
    if other_repos.is_empty() {
        return None;
    }
    let mut texts: Vec<String> = Vec::new();
    if !title.trim().is_empty() {
        texts.push(title.to_string());
    }
    if !done_when.trim().is_empty() {
        texts.push(done_when.to_string());
    }
    if let Some(ref babs) = resolved_brief {
        if babs.is_file() {
            if let Some(content) = read_text_capped(babs, 256 * 1024) {
                texts.push(content);
            }
        }
    }
    let cur_raw_path = Path::new(cur_repo);
    let mut cur_strip_roots: Vec<&Path> = vec![cur_path.as_path()];
    if cur_raw_path != cur_path.as_path() {
        cur_strip_roots.push(cur_raw_path);
    }

    let mut cur_tokens: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for f in files {
        let norm = f.trim().trim_start_matches("./").trim_end_matches('/');
        if !norm.is_empty() {
            cur_tokens.insert(norm.to_string());
        }
    }
    for text in &texts {
        for m in crate::brief_check::scan_path_mentions(text, &cur_strip_roots) {
            let norm = m.path.trim_end_matches('/').to_string();
            if !norm.is_empty() {
                cur_tokens.insert(norm);
            }
        }
    }

    // Track (display_token, matching_other_indices) for mentions that resolve to at least one known repo.
    let mut resolved: Vec<(String, Vec<usize>)> = Vec::new();
    for tok in &cur_tokens {
        if cur_path.join(tok).exists() {
            // At least one mentioned path exists in current repo -> not exclusively another repo.
            return None;
        }
        let hits: Vec<usize> = other_repos
            .iter()
            .enumerate()
            .filter_map(|(idx, r)| r.join(tok).exists().then_some(idx))
            .collect();
        if !hits.is_empty() {
            resolved.push((tok.clone(), hits));
        }
    }

    // Also detect absolute paths explicitly rooted inside another registered repo.
    let mut seen_abs_other: HashSet<(usize, String)> = HashSet::new();
    for (idx, other) in other_repos.iter().enumerate() {
        let roots = [other.as_path()];
        for text in &texts {
            for m in crate::brief_check::scan_path_mentions(text, &roots) {
                let norm = m.path.trim_end_matches('/').to_string();
                if norm.is_empty() || cur_tokens.contains(&norm) {
                    continue;
                }
                if other.join(&norm).exists() && seen_abs_other.insert((idx, norm.clone())) {
                    resolved.push((norm, vec![idx]));
                }
            }
        }
    }

    if resolved.is_empty() {
        return None;
    }

    let common_others: Vec<usize> = (0..other_repos.len())
        .filter(|idx| resolved.iter().all(|(_, hits)| hits.contains(idx)))
        .collect();
    if common_others.len() != 1 {
        return None;
    }

    let target = &other_repos[common_others[0]];
    let target_s = target.to_string_lossy().into_owned();
    let mut samples: Vec<&str> = Vec::new();
    for (tok, _) in &resolved {
        if !samples.contains(&tok.as_str()) {
            samples.push(tok.as_str());
            if samples.len() >= 2 {
                break;
            }
        }
    }
    let sample_str = if resolved.len() > samples.len() {
        format!("{} 等 {} 处", samples.join("、"), resolved.len())
    } else {
        samples.join("、")
    };
    Some(format!(
        "提示：标题/说明点名的路径（{}）在当前仓库 {} 不存在，均位于已登记仓库 {}（{}）；如需改仓库：delegate work wait {} --repo {}",
        sample_str,
        short_repo_name(cur_repo),
        short_repo_name(&target_s),
        target_s,
        work_id,
        shell_quote(&target_s),
    ))
}

pub(super) fn emit_reconcile_events_and_dispatch(
    state: &Path,
    outcome: &ReconcileOutcome,
) -> Vec<(WorkItem, Result<String, String>)> {
    for item in &outcome.unlocked_ready {
        events::emit(
            item.latest_run_id().unwrap_or(""),
            &item.repo,
            "work_ready",
            json!({
                "workId": item.id,
                "name": item.title,
                "brief": item.brief,
                "waitOn": item.wait_on,
            }),
        );
    }
    for item in &outcome.defer_expired {
        events::emit(
            item.latest_run_id().unwrap_or(""),
            &item.repo,
            "work_defer_expired",
            json!({
                "workId": item.id,
                "name": item.title,
                "reason": item.defer_reason,
            }),
        );
    }
    for (item, reason) in &outcome.stale_items {
        events::emit(
            item.latest_run_id().unwrap_or(""),
            &item.repo,
            "work_stale",
            json!({
                "workId": item.id,
                "name": item.title,
                "state": item.state,
                "reason": reason,
            }),
        );
    }

    let snapshot_items = if !outcome.to_auto_dispatch.is_empty() || !outcome.to_fill_dispatch.is_empty() {
        load_raw(state)
    } else {
        Vec::new()
    };

    let mut dispatched = Vec::new();
    for item in &outcome.to_auto_dispatch {
        let Some(ad) = &item.auto_dispatch else {
            continue;
        };
        let target_repo = resolve_auto_dispatch_repo(item, &snapshot_items, state);
        let event_repo = if !target_repo.is_empty() {
            target_repo.as_str()
        } else {
            item.repo.as_str()
        };
        let shadow_hold = if !is_readonly_start_args(&ad.start_args) {
            let repo_hint = (!event_repo.is_empty()).then(|| Path::new(event_repo));
            crate::agy_accounts::resolve_start_args_quota_pool(&ad.start_args, repo_hint).and_then(
                |pool| match crate::agy_accounts::check_write_quota_headroom_in(
                    state,
                    pool,
                    epoch() as i64,
                ) {
                    crate::agy_accounts::HeadroomCheck::WouldHold(d) => Some(d),
                    _ => None,
                },
            )
        } else {
            None
        };
        let res = dispatch_work_auto(state, item, ad, &target_repo);
        if let Some(d) = shadow_hold {
            let run_id = res.as_deref().unwrap_or("");
            let _ = events::emit_in(
                state,
                run_id,
                event_repo,
                "quota_would_hold",
                d.event_payload("work_auto", Some(&item.id), None),
            );
        }
        let mut dispatched_item = item.clone();
        if !target_repo.is_empty() {
            dispatched_item.repo = target_repo.clone();
        }
        match &res {
            Ok(new_run) => {
                // Record dispatchedRun and resolved target repo on the work item
                if let Ok(_guard) = crate::locks::acquire_state(state) {
                    let mut items = load_raw(state);
                    if let Some(w) = items.iter_mut().find(|w| w.id == item.id) {
                        if !target_repo.is_empty() {
                            w.repo = target_repo.clone();
                            w.repos.retain(|r| r != &target_repo);
                        }
                        if let Some(wad) = w.auto_dispatch.as_mut() {
                            wad.dispatched_run = new_run.clone();
                            if !target_repo.is_empty() {
                                wad.repo = target_repo.clone();
                                if wad.cwd.is_empty() || !path_is_inside(&wad.cwd, &target_repo) {
                                    wad.cwd = target_repo.clone();
                                }
                            }
                        }
                        w.add_run(
                            new_run,
                            None,
                            (!event_repo.is_empty()).then_some(event_repo),
                        );
                        let now_iso = iso();
                        w.set_state("active", &now_iso);
                        let _ = save_raw(state, &items);
                    }
                }
                events::emit(
                    new_run,
                    event_repo,
                    "work_dispatched",
                    json!({
                        "workId": item.id,
                        "name": item.title,
                        "nextRun": new_run,
                        "brief": ad.prompt_file,
                        "repo": event_repo,
                    }),
                );
            }
            Err(err) => {
                events::emit(
                    "",
                    event_repo,
                    "work_ready",
                    json!({
                        "workId": item.id,
                        "name": item.title,
                        "repo": event_repo,
                        "autoDispatchError": err,
                    }),
                );
            }
        }
        dispatched.push((dispatched_item, res));
    }

    for cand in &outcome.to_fill_dispatch {
        let item = &cand.item;
        let Some(ad) = &item.auto_dispatch else {
            continue;
        };
        if !try_claim_fill_item(state, &item.id) {
            continue;
        }
        let target_repo = resolve_auto_dispatch_repo(item, &snapshot_items, state);
        let event_repo = if !target_repo.is_empty() {
            target_repo.as_str()
        } else {
            item.repo.as_str()
        };
        let shadow_hold = if !is_readonly_start_args(&ad.start_args) {
            let repo_hint = (!event_repo.is_empty()).then(|| Path::new(event_repo));
            crate::agy_accounts::resolve_start_args_quota_pool(&ad.start_args, repo_hint).and_then(
                |pool| match crate::agy_accounts::check_write_quota_headroom_in(
                    state,
                    pool,
                    epoch() as i64,
                ) {
                    crate::agy_accounts::HeadroomCheck::WouldHold(d) => Some(d),
                    _ => None,
                },
            )
        } else {
            None
        };
        let res = dispatch_work_auto(state, item, ad, &target_repo);
        if let Some(d) = shadow_hold {
            let run_id = res.as_deref().unwrap_or("");
            let _ = events::emit_in(
                state,
                run_id,
                event_repo,
                "quota_would_hold",
                d.event_payload("fill", Some(&item.id), None),
            );
        }
        let mut dispatched_item = item.clone();
        if !target_repo.is_empty() {
            dispatched_item.repo = target_repo.clone();
        }
        match &res {
            Ok(new_run) => {
                if let Ok(_guard) = crate::locks::acquire_state(state) {
                    let mut items = load_raw(state);
                    if let Some(w) = items.iter_mut().find(|w| w.id == item.id) {
                        if !target_repo.is_empty() {
                            w.repo = target_repo.clone();
                            w.repos.retain(|r| r != &target_repo);
                        }
                        if let Some(wad) = w.auto_dispatch.as_mut() {
                            wad.dispatched_run = new_run.clone();
                            if !target_repo.is_empty() {
                                wad.repo = target_repo.clone();
                                if wad.cwd.is_empty() || !path_is_inside(&wad.cwd, &target_repo) {
                                    wad.cwd = target_repo.clone();
                                }
                            }
                        }
                        w.add_run(
                            new_run,
                            None,
                            (!event_repo.is_empty()).then_some(event_repo),
                        );
                        let now_iso = iso();
                        w.set_state("active", &now_iso);
                        let _ = save_raw(state, &items);
                    }
                    // Also remove claim while holding state lock.
                    let cpath = fill_claims_path(state);
                    let mut doc = json(&cpath);
                    if let Some(map) = doc.as_object_mut() {
                        if map.remove(&item.id).is_some() {
                            let _ = write_json(&cpath, &doc);
                        }
                    }
                } else {
                    release_fill_claim(state, &item.id);
                }
                events::emit(
                    new_run,
                    event_repo,
                    "work_dispatched",
                    json!({
                        "workId": item.id,
                        "name": item.title,
                        "nextRun": new_run,
                        "brief": ad.prompt_file,
                        "repo": event_repo,
                        "reason": "fill",
                        "class": item.class,
                        "activeWriteRuns": cand.active_writes,
                    }),
                );
            }
            Err(err) => {
                release_fill_claim(state, &item.id);
                events::emit(
                    "",
                    event_repo,
                    "work_ready",
                    json!({
                        "workId": item.id,
                        "name": item.title,
                        "repo": event_repo,
                        "reason": "fill",
                        "autoDispatchError": err,
                    }),
                );
            }
        }
        dispatched.push((dispatched_item, res));
    }
    dispatched
}

/// Decide whether `dispatch_work_auto` should override `DELEGATE_CALLER` for the spawned
/// `delegate start` process.
/// - Returns `None` to let the child naturally inherit the current triggering process's
///   caller environment (preserving `ANTIGRAVITY_CONVERSATION_ID` / `callerSource`, etc.)
///   whenever there is an active current caller and `stored_caller` is empty, identical to
///   the current caller, or no longer alive.
/// - Returns `Some(stored_caller)` to preserve a distinct, still-alive initiator caller
///   (or when the triggering process itself has no caller).
pub(super) fn resolve_auto_dispatch_caller_env_with<'a>(
    stored_caller: &'a str,
    current_caller: Option<&str>,
    is_alive: impl FnOnce(&str) -> bool,
) -> Option<&'a str> {
    let stored = stored_caller.trim();
    if stored.is_empty() {
        return None;
    }
    if let Some(cur) = current_caller.map(str::trim).filter(|c| !c.is_empty()) {
        if stored == cur || !is_alive(stored) {
            return None;
        }
    }
    Some(stored)
}

fn dispatch_work_auto(
    state: &Path,
    item: &WorkItem,
    ad: &AutoDispatch,
    target_repo: &str,
) -> Res<String> {
    let mut cmd = Command::new(script());
    cmd.arg("start")
        .arg("--json")
        .arg("--work")
        .arg(&item.id)
        .arg("--name")
        .arg(clip_chars(&item.title, 24))
        .arg("--prompt-file")
        .arg(&ad.prompt_file)
        .args(&ad.start_args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if !target_repo.is_empty() && Path::new(target_repo).is_dir() {
        if !item.repo_explicit
            && !ad.cwd.is_empty()
            && Path::new(&ad.cwd).is_dir()
            && path_is_inside(&ad.cwd, target_repo)
        {
            cmd.current_dir(&ad.cwd);
        } else {
            cmd.current_dir(target_repo);
        }
    } else if !ad.cwd.is_empty() && Path::new(&ad.cwd).is_dir() {
        cmd.current_dir(&ad.cwd);
    } else if !item.repo.is_empty() && Path::new(&item.repo).is_dir() {
        cmd.current_dir(&item.repo);
    }
    for guard in GUARDS {
        cmd.env_remove(guard);
    }
    let runs_belongs_to_other_repo = |runs_path: &str| -> bool {
        if runs_path.is_empty() || target_repo.is_empty() || path_is_inside(runs_path, target_repo) {
            return false;
        }
        let cur = current_repo_str();
        (!ad.repo.is_empty() && path_is_inside(runs_path, &ad.repo))
            || (!item.repo.is_empty() && path_is_inside(runs_path, &item.repo))
            || (!cur.is_empty() && path_is_inside(runs_path, &cur))
    };
    if !ad.runs_dir.is_empty() {
        if runs_belongs_to_other_repo(&ad.runs_dir) {
            cmd.env_remove("DELEGATE_RUNS");
            cmd.env_remove("PI_DELEGATE_RUNS");
        } else {
            cmd.env("DELEGATE_RUNS", &ad.runs_dir);
        }
    } else if let Some(inherited) = std::env::var_os("DELEGATE_RUNS")
        .or_else(|| std::env::var_os("PI_DELEGATE_RUNS"))
        .filter(|v| !v.is_empty())
    {
        if runs_belongs_to_other_repo(&inherited.to_string_lossy()) {
            cmd.env_remove("DELEGATE_RUNS");
            cmd.env_remove("PI_DELEGATE_RUNS");
        }
    }
    let stored_caller = if !ad.caller.is_empty() {
        ad.caller.as_str()
    } else {
        item.caller.as_str()
    };
    let cur_caller = caller();
    if let Some(override_caller) = resolve_auto_dispatch_caller_env_with(
        stored_caller,
        cur_caller.as_deref(),
        |c| crate::hook_check::is_caller_alive_in(state, c),
    ) {
        cmd.env("DELEGATE_CALLER", override_caller);
    }
    let out = cmd.output().map_err(|e| format!("spawn delegate start: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() {
        return Err(format!(
            "delegate start exited {}: {}",
            out.status.code().unwrap_or(1),
            clip(stderr.trim(), 200)
        ));
    }
    for line in stdout.lines() {
        let t = line.trim();
        if t.starts_with('{') {
            if let Ok(v) = serde_json::from_str::<Value>(t) {
                let rid = s(&v, "run");
                if !rid.is_empty() {
                    return Ok(rid.to_string());
                }
            }
        }
    }
    Err("delegate start produced no run JSON".into())
}

