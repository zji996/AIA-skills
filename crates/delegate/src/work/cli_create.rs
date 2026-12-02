use super::*;

pub(super) fn add_cmd(args: &[String]) -> Res<i32> {
    let ParsedWaitArgs {
        positional,
        wf,
        json_mode,
        extra,
    } = parse_wait_conditions(args, false)?;

    let owner_kind_raw = extra.get("--owner-kind").and_then(|v| v.last()).cloned();
    let explicit_id_raw = extra
        .get("--qid")
        .or_else(|| extra.get("--id"))
        .and_then(|v| v.last())
        .cloned();
    let ask_raw = extra.get("--ask").and_then(|v| v.last()).cloned();
    let rec_raw = extra
        .get("--recommendation")
        .or_else(|| extra.get("--rec"))
        .and_then(|v| v.last())
        .cloned();
    let if_undecided_raw = extra
        .get("--if-undecided")
        .and_then(|v| v.last())
        .cloned();
    let cost_raw = extra.get("--cost").and_then(|v| v.last()).cloned();
    let drop_path = match extra.get("--drop-path").and_then(|v| v.last()) {
        Some(raw) => crate::config::validate_relative_drop_path(raw, "--drop-path")?,
        None => String::new(),
    };

    let needs_owner_kind = match extra.get("--needs-owner").and_then(|v| v.last()) {
        Some(raw) => {
            let k = raw.trim();
            if !NEEDS_OWNER_KINDS.contains(&k) {
                return Err(format!(
                    "invalid --needs-owner '{k}' (expected: {})",
                    NEEDS_OWNER_KINDS.join("|")
                ));
            }
            if owner_kind_raw.is_some()
                || explicit_id_raw.as_deref().is_some_and(is_owner_id)
            {
                return Err("--needs-owner cannot be combined with --owner-kind".into());
            }
            Some(k.to_string())
        }
        None => None,
    };

    let is_owner_item = needs_owner_kind.is_none()
        && (owner_kind_raw.is_some()
            || ask_raw.is_some()
            || rec_raw.is_some()
            || if_undecided_raw.is_some()
            || cost_raw.is_some()
            || !drop_path.is_empty()
            || explicit_id_raw.as_deref().is_some_and(is_owner_id));

    let pos_title = positional.join(" ").trim().to_string();
    let (title, owner_info, needs_owner_fields) = if is_owner_item {
        let kind = owner_kind_raw
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("owner work item requires --owner-kind <act|nod|card|direction>")?;
        if !OWNER_KINDS.contains(&kind) {
            return Err(format!(
                "invalid --owner-kind '{kind}' (expected: {})",
                OWNER_KINDS.join("|")
            ));
        }
        if kind == "direction" {
            let ask = ask_raw
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| pos_title.clone());
            let final_title = if pos_title.is_empty() {
                ask.clone()
            } else {
                pos_title
            };
            if final_title.is_empty() {
                return Err("usage: delegate work add --owner-kind direction --ask \"<方向问题>\" [--qid D003] [--brief <path>]".into());
            }
            (
                final_title,
                Some(OwnerInfo {
                    kind: kind.to_string(),
                    ask,
                    recommendation: rec_raw.as_deref().map(str::trim).unwrap_or("").to_string(),
                    if_undecided: if_undecided_raw
                        .as_deref()
                        .map(str::trim)
                        .unwrap_or("")
                        .to_string(),
                    cost: cost_raw.as_deref().map(str::trim).unwrap_or("").to_string(),
                    drop_path: drop_path.clone(),
                    last_drop_hint: String::new(),
                }),
                None,
            )
        } else {
            let validated = validate_owner_fields(
                ask_raw.as_deref(),
                rec_raw.as_deref(),
                if_undecided_raw.as_deref(),
                cost_raw.as_deref(),
                (!pos_title.is_empty()).then_some(pos_title.as_str()),
            )?;
            let final_title = if pos_title.is_empty() {
                validated.ask.clone()
            } else {
                pos_title
            };
            (
                final_title,
                Some(OwnerInfo {
                    kind: kind.to_string(),
                    ask: validated.ask,
                    recommendation: validated.recommendation,
                    if_undecided: validated.if_undecided,
                    cost: validated.cost,
                    drop_path: drop_path.clone(),
                    last_drop_hint: String::new(),
                }),
                None,
            )
        }
    } else {
        if pos_title.is_empty() {
            return Err("usage: delegate work add \"<title>\" [--done-when \"…\"] [--brief <path>] [--after-applied <run>] [--wait-owner <Qxx>] [--needs-owner nod|act|card --ask \"…\" --recommendation \"…\" --if-undecided \"…\" --cost \"…\"] [--auto -- <start-args>]".into());
        }
        let no_fields = if needs_owner_kind.is_some() {
            Some(validate_owner_fields(
                ask_raw.as_deref(),
                rec_raw.as_deref(),
                if_undecided_raw.as_deref(),
                cost_raw.as_deref(),
                Some(pos_title.as_str()),
            )?)
        } else {
            None
        };
        (pos_title, None, no_fields)
    };

    let explicit_id = if let Some(raw_id) = explicit_id_raw {
        let norm = normalize_work_id(&raw_id).ok_or_else(|| {
            format!("invalid id '{raw_id}' (expected Qxx, Dxxx, or Wxxx)")
        })?;
        if owner_info.is_some() && !is_owner_id(&norm) {
            return Err(format!(
                "owner work item id must start with Q or D (got '{norm}')"
            ));
        }
        Some(norm)
    } else {
        None
    };

    let explicit_repo = extra.get("--repo").and_then(|v| v.last());
    let repo_explicit = explicit_repo.is_some();
    let repo = match explicit_repo {
        Some(p) => normalize_repo_arg(p)?,
        None => current_repo_str(),
    };
    let done_when = extra
        .get("--done-when")
        .and_then(|v| v.last())
        .cloned()
        .unwrap_or_default();
    let work_class = match extra.get("--class").and_then(|v| v.last()) {
        Some(raw) => validate_work_class(raw)?,
        None => String::new(),
    };
    let mut files: Vec<String> = Vec::new();
    if let Some(raw_files) = extra.get("--files") {
        for raw in raw_files {
            for part in raw.split(',') {
                let norm = crate::fill::normalize_rel_path(part);
                if !norm.is_empty() && !norm.contains('\0') && !files.contains(&norm) {
                    files.push(norm);
                }
            }
        }
    }
    let brief = wf.brief.unwrap_or_default();
    let auto_dispatch = if wf.auto {
        Some(build_auto_dispatch(
            &brief,
            &wf.start_args,
            &repo,
            repo_explicit,
        )?)
    } else {
        None
    };

    let state = state_dir();
    fs::create_dir_all(&state).map_err(|e| format!("{}: {e}", state.display()))?;
    touch_caller_session();
    let cur_caller = caller().unwrap_or_default();
    let now_iso = iso();
    let should_warn_owner_kw = owner_info.is_none()
        && wf.wait_on.is_empty()
        && needs_owner_kind.is_none()
        && matches_owner_wait_keyword(&title, &done_when);
    let warn_title = title.clone();
    let warn_done_when = done_when.clone();
    let warn_brief = brief.clone();
    let warn_files = files.clone();

    let extra_conds: Vec<(&str, &str)> = wf
        .wait_on
        .iter()
        .chain(wf.verify_on.iter())
        .map(|c| (repo.as_str(), c.as_str()))
        .collect();
    let prefetch = prefetch_reconcile_for_state(&state, &extra_conds);
    let (created_id, created_owner_id, outcome) = {
        let _guard = crate::locks::acquire_state(&state).map_err(|e| e.to_string())?;
        let mut items = load_raw(&state);
        let _ = migrate_legacy_locked(&state, &mut items);

        let mut wait_on = wf.wait_on;
        let mut owner_ref = wf.owner_ref.unwrap_or_default();
        let created_q = if let (Some(ref kind), Some(ref nf)) =
            (&needs_owner_kind, &needs_owner_fields)
        {
            let qid = next_owner_id(&items, kind);
            let q_item = WorkItem {
                id: qid.clone(),
                title: title.clone(),
                repo: repo.clone(),
                repo_explicit,
                state: "attention".to_string(),
                owner: Some(OwnerInfo {
                    kind: kind.clone(),
                    ask: nf.ask.clone(),
                    recommendation: nf.recommendation.clone(),
                    if_undecided: nf.if_undecided.clone(),
                    cost: nf.cost.clone(),
                    drop_path: drop_path.clone(),
                    last_drop_hint: String::new(),
                }),
                created_at: now_iso.clone(),
                updated_at: now_iso.clone(),
                state_since: now_iso.clone(),
                origin: "manual".into(),
                caller: cur_caller.clone(),
                ..Default::default()
            };
            items.push(q_item);
            let cond = format!("owner:{qid}");
            if !wait_on.contains(&cond) {
                wait_on.push(cond);
            }
            if owner_ref.is_empty() {
                owner_ref = qid.clone();
            }
            Some(qid)
        } else {
            None
        };

        let id = if let Some(ref eid) = explicit_id {
            if items.iter().any(|w| w.id == *eid) {
                return Err(format!("work item '{eid}' already exists"));
            }
            eid.clone()
        } else if let Some(ref ow) = owner_info {
            next_owner_id(&items, &ow.kind)
        } else {
            next_id_locked(&state, &items)
        };
        if has_work_cycle(&items, &id, &wait_on) {
            return Err("dependency cycle detected in --after-work / --after-applied".into());
        }

        let init_state = if !wait_on.is_empty() {
            "blocked"
        } else if let Some(ref ow) = owner_info {
            if ow.kind == "direction" {
                "active"
            } else {
                "attention"
            }
        } else if brief.trim().is_empty()
            && auto_dispatch.is_none()
            && (wf.verify_on.iter().any(|c| c.starts_with("human:"))
                || wf.needs_verify.unwrap_or(false))
        {
            "verify"
        } else {
            "ready"
        };
        let mut item = WorkItem {
            id: id.clone(),
            title,
            repo: repo.clone(),
            repo_explicit,
            state: init_state.to_string(),
            class: work_class,
            files,
            done_when,
            needs_verify: wf.needs_verify.unwrap_or(false),
            wait_on,
            verify_on: wf.verify_on,
            auto_dispatch,
            brief,
            owner: owner_info,
            owner_ref,
            created_at: now_iso.clone(),
            updated_at: now_iso.clone(),
            state_since: now_iso.clone(),
            origin: "manual".into(),
            caller: cur_caller,
            ..Default::default()
        };

        if let Some(arts) = extra.get("--artifact") {
            for p in arts {
                if !p.trim().is_empty() {
                    item.artifacts.push(ArtifactItem {
                        path: p.trim().to_string(),
                        source_run: String::new(),
                        added_at: now_iso.clone(),
                        note: String::new(),
                    });
                }
            }
        }
        if let Some(fups) = extra.get("--followup") {
            for text in fups {
                let t = text.trim();
                if !t.is_empty() {
                    let fid = item.followups.len() + 1;
                    item.followups.push(FollowupItem {
                        id: fid,
                        kind: "note".into(),
                        text: t.to_string(),
                        anchor: String::new(),
                        source_run: String::new(),
                        done: false,
                        created_at: now_iso.clone(),
                        done_at: None,
                    });
                }
            }
        }
        if let Some(run_refs) = extra.get("--run") {
            let empty_dirs = BTreeMap::new();
            for r in run_refs {
                let rdir = find_run_dir(r, &empty_dirs, &state);
                let rid = rdir
                    .as_ref()
                    .map(|p| events::run_id_for(p, &json(p.join("meta.json"))))
                    .unwrap_or_else(|| r.clone());
                item.add_run(&rid, rdir.as_deref(), Some(&repo));
            }
        }

        items.push(item);
        let _ = crate::owner_drop::sync_locked(&state, &mut items, None);
        let rec = reconcile_all_locked_with_prefetch(&state, &mut items, None, Some(&prefetch));
        save_raw(&state, &items)?;
        (id, created_q, rec)
    };

    let _ = emit_reconcile_events_and_dispatch(&state, &outcome);
    if should_warn_owner_kw {
        eprintln!("{OWNER_WAIT_WARNING}");
    }
    if let Some(cross_warn) = detect_cross_repo_add_warning(
        &state,
        &repo,
        &created_id,
        &warn_title,
        &warn_done_when,
        &warn_brief,
        &warn_files,
    ) {
        eprintln!("{cross_warn}");
    }
    let items = load_raw(&state);
    let final_item = items.iter().find(|w| w.id == created_id).unwrap();
    let now_epoch = epoch() as i64;
    if json_mode {
        println!("{}", final_item.to_json());
    } else {
        println!(
            "已建工作项：[{}] {} · {} · 卡片：delegate work show {}",
            final_item.id,
            final_item.title,
            final_item.state,
            final_item.id
        );
        if !final_item.wait_on.is_empty() {
            let owner_note = created_owner_id
                .as_ref()
                .map(|qid| format!("（已建所有者项 [{qid}]）"))
                .unwrap_or_default();
            println!(
                "前置：{}{owner_note}",
                focus_for_item(final_item, &items, &state, now_epoch)
            );
        }
    }
    Ok(0)
}


pub(super) fn ask_cmd(args: &[String]) -> Res<i32> {
    let mut positional: Vec<String> = Vec::new();
    let mut kind_flag: Option<String> = None;
    let mut title_flag: Option<String> = None;
    let mut rec_raw: Option<String> = None;
    let mut if_undecided_raw: Option<String> = None;
    let mut cost_raw: Option<String> = None;
    let mut blocks_raw: Vec<String> = Vec::new();
    let mut drop_path_raw: Option<String> = None;
    let mut brief_raw: Option<String> = None;
    let mut repo_raw: Option<String> = None;
    let mut class_raw: Option<String> = None;
    let mut qid_raw: Option<String> = None;
    let mut json_mode = crate::output::json_enabled();

    let usage = "delegate work ask [nod|act|card|direction] \"<具体问句>\" [--kind K] [--title \"<短标题>\"] --rec \"<推荐>\" --if-undecided \"<不定后果>\" --cost \"<成本>\" [--blocks W318[,W319]] [--drop-path <rel>] [--brief <file>] [--repo <dir>] [--class <c>] [--qid Qxx|Dxxx] [--json]";
    let valid_flags = [
        "--kind",
        "--title",
        "--rec",
        "--recommendation",
        "--if-undecided",
        "--cost",
        "--blocks",
        "--drop-path",
        "--brief",
        "--repo",
        "--class",
        "--qid",
        "--id",
        "--json",
    ];

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let (key, inline) = a
            .split_once('=')
            .map_or((a.as_str(), None), |(k, v)| (k, Some(v)));
        let take_val = |k: &str, idx: &mut usize| -> Res<String> {
            match inline {
                Some(v) => Ok(v.to_string()),
                None => {
                    *idx += 1;
                    args.get(*idx)
                        .cloned()
                        .ok_or_else(|| format!("argument {k}: expected one argument"))
                }
            }
        };
        match key {
            "--json" => json_mode = true,
            "--kind" => kind_flag = Some(take_val(key, &mut i)?),
            "--title" => title_flag = Some(take_val(key, &mut i)?),
            "--rec" | "--recommendation" => rec_raw = Some(take_val(key, &mut i)?),
            "--if-undecided" => if_undecided_raw = Some(take_val(key, &mut i)?),
            "--cost" => cost_raw = Some(take_val(key, &mut i)?),
            "--blocks" => blocks_raw.push(take_val(key, &mut i)?),
            "--drop-path" => drop_path_raw = Some(take_val(key, &mut i)?),
            "--brief" => brief_raw = Some(take_val(key, &mut i)?),
            "--repo" => repo_raw = Some(take_val(key, &mut i)?),
            "--class" => class_raw = Some(take_val(key, &mut i)?),
            "--qid" | "--id" => qid_raw = Some(take_val(key, &mut i)?),
            other if other.starts_with('-') => {
                return Err(unrecognized_arg(a, &valid_flags, usage));
            }
            other => positional.push(other.to_string()),
        }
        i += 1;
    }

    let kind_from_flag = match kind_flag.as_deref() {
        Some(raw) => {
            let k = raw.trim();
            if !OWNER_KINDS.contains(&k) {
                return Err(format!(
                    "invalid --kind '{k}' (expected: {}){}",
                    OWNER_KINDS.join("|"),
                    suggest_owner_kind(k)
                ));
            }
            Some(k.to_string())
        }
        None => None,
    };

    let (kind, ask_str) = match positional.len() {
        0 => return Err(format!("usage: {usage}")),
        1 => {
            let p0 = positional[0].trim();
            if OWNER_KINDS.contains(&p0) {
                return Err(format!(
                    "delegate work ask {p0} 缺少 <具体问句>（例：delegate work ask {p0} \"是否允许…？\" --rec \"…\" --if-undecided \"…\" --cost \"…\"）"
                ));
            }
            let k = kind_from_flag.unwrap_or_else(|| "nod".to_string());
            (k, p0.to_string())
        }
        2 => {
            let k0 = positional[0].trim();
            let ask0 = positional[1].trim();
            if !OWNER_KINDS.contains(&k0) {
                return Err(format!(
                    "invalid owner kind '{k0}' (expected: {}){}",
                    OWNER_KINDS.join("|"),
                    suggest_owner_kind(k0)
                ));
            }
            if let Some(ref kf) = kind_from_flag {
                if kf != k0 {
                    return Err(format!(
                        "冲突的类别：位置参数 '{k0}' 与 --kind '{kf}' 不一致"
                    ));
                }
            }
            (k0.to_string(), ask0.to_string())
        }
        _ => {
            return Err(
                "delegate work ask 收到过多位置参数（问句如含空格请用引号括起来，例如：delegate work ask nod \"是否允许…？\" --rec \"…\" --if-undecided \"…\" --cost \"…\"）"
                    .into(),
            );
        }
    };

    if ask_str.is_empty() {
        return Err("delegate work ask 需要非空 <具体问句>".into());
    }

    let explicit_title = match title_flag.as_deref() {
        Some(raw) => {
            let t = raw.trim();
            if t.is_empty() {
                return Err("--title requires a non-empty value".into());
            }
            Some(t.to_string())
        }
        None => None,
    };

    let drop_path = match drop_path_raw.as_deref() {
        Some(raw) => crate::config::validate_relative_drop_path(raw, "--drop-path")?,
        None => String::new(),
    };

    let (final_title, owner_info) = if kind == "direction" {
        let t = explicit_title.unwrap_or_else(|| clip_chars(&ask_str, 60));
        (
            t,
            OwnerInfo {
                kind: kind.clone(),
                ask: ask_str.clone(),
                recommendation: rec_raw.as_deref().map(str::trim).unwrap_or("").to_string(),
                if_undecided: if_undecided_raw
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("")
                    .to_string(),
                cost: cost_raw.as_deref().map(str::trim).unwrap_or("").to_string(),
                drop_path,
                last_drop_hint: String::new(),
            },
        )
    } else {
        let validated = validate_owner_fields(
            Some(ask_str.as_str()),
            rec_raw.as_deref(),
            if_undecided_raw.as_deref(),
            cost_raw.as_deref(),
            explicit_title.as_deref(),
        )?;
        let t = explicit_title.unwrap_or_else(|| clip_chars(&validated.ask, 60));
        (
            t,
            OwnerInfo {
                kind: kind.clone(),
                ask: validated.ask,
                recommendation: validated.recommendation,
                if_undecided: validated.if_undecided,
                cost: validated.cost,
                drop_path,
                last_drop_hint: String::new(),
            },
        )
    };

    let explicit_id = if let Some(raw_id) = qid_raw {
        let norm = normalize_work_id(&raw_id)
            .ok_or_else(|| format!("invalid id '{raw_id}' (expected Qxx or Dxxx)"))?;
        if !is_owner_id(&norm) {
            return Err(format!(
                "owner work item id must start with Q or D (got '{norm}')"
            ));
        }
        Some(norm)
    } else {
        None
    };

    let mut blocks_ids: Vec<String> = Vec::new();
    for raw in &blocks_raw {
        let mut parsed_any = false;
        for part in raw.split(',') {
            let tok = part.trim();
            if tok.is_empty() {
                continue;
            }
            let norm = normalize_work_id(tok)
                .ok_or_else(|| format!("invalid --blocks work id '{tok}' (expected W001...)"))?;
            if !blocks_ids.contains(&norm) {
                blocks_ids.push(norm);
            }
            parsed_any = true;
        }
        if !parsed_any {
            return Err("argument --blocks: expected one or more work ids (e.g. W318 or W318,W319)".into());
        }
    }

    let repo_explicit = repo_raw.is_some();
    let repo = match repo_raw.as_deref() {
        Some(p) => normalize_repo_arg(p)?,
        None => current_repo_str(),
    };
    let work_class = match class_raw.as_deref() {
        Some(raw) => validate_work_class(raw)?,
        None => String::new(),
    };
    let brief = brief_raw.unwrap_or_default();

    let state = state_dir();
    fs::create_dir_all(&state).map_err(|e| format!("{}: {e}", state.display()))?;
    touch_caller_session();
    let cur_caller = caller().unwrap_or_default();
    let now_iso = iso();
    let prefetch = prefetch_reconcile_for_state(&state, &[]);

    let (created_id, dup_warnings, hooked_targets, outcome) = {
        let _guard = crate::locks::acquire_state(&state).map_err(|e| e.to_string())?;
        let mut items = load_raw(&state);
        let _ = migrate_legacy_locked(&state, &mut items);

        let qid = if let Some(ref eid) = explicit_id {
            if items.iter().any(|w| w.id == *eid) {
                return Err(format!("work item '{eid}' already exists"));
            }
            eid.clone()
        } else {
            next_owner_id(&items, &kind)
        };

        // Atomically validate all --blocks targets before any mutation
        let mut target_positions: Vec<usize> = Vec::with_capacity(blocks_ids.len());
        let owner_cond = format!("owner:{qid}");
        for tid in &blocks_ids {
            let Some(pos) = items.iter().position(|w| w.id == *tid) else {
                return Err(format!(
                    "work item '{tid}' not found (list with: delegate work --all)"
                ));
            };
            if items[pos].state == "done" {
                return Err(format!("work item '{tid}' is already done"));
            }
            if items[pos].owner.is_some() {
                return Err(format!(
                    "work item '{tid}' is an owner item and cannot be targeted by --blocks"
                ));
            }
            if has_work_cycle(&items, tid, std::slice::from_ref(&owner_cond)) {
                return Err(format!("dependency cycle detected when blocking '{tid}'"));
            }
            target_positions.push(pos);
        }

        // Same-repo duplicate check (non-blocking, stderr only)
        let repo_key = canonical_repo_key(&repo);
        let new_toks = tokenize_for_match(&owner_info.ask);
        let mut dups: Vec<String> = Vec::new();
        for existing in &items {
            if existing.state == "done" || existing.owner.is_none() {
                continue;
            }
            if !repo_key.is_empty() && canonical_repo_key(&existing.repo) != repo_key {
                continue;
            }
            let existing_ow = existing.owner.as_ref().unwrap();
            let existing_ask = if existing_ow.ask.trim().is_empty() {
                existing.title.as_str()
            } else {
                existing_ow.ask.as_str()
            };
            let existing_waiters = waiting_work_for_owner(&existing.id, &items);
            let shared_blocks: Vec<&str> = blocks_ids
                .iter()
                .filter(|bid| existing_waiters.iter().any(|w| &w.id == *bid))
                .map(String::as_str)
                .collect();
            let mut reason_tag = if !shared_blocks.is_empty() {
                Some(format!("已阻塞 {}", shared_blocks.join("、")))
            } else {
                None
            };
            if reason_tag.is_none() && new_toks.len() >= 2 {
                let old_toks = tokenize_for_match(&format!("{} {}", existing.title, existing_ask));
                if old_toks.len() >= 2 {
                    let shared = new_toks.intersection(&old_toks).count();
                    let denom = new_toks.len().min(old_toks.len()).max(1);
                    let ratio = shared as f64 / denom as f64;
                    if (shared >= 2 && ratio >= 0.5) || (shared >= 3 && ratio >= 0.45) {
                        reason_tag = Some(format!("问句相近（重合 {shared} 词）"));
                    }
                }
            }
            if let Some(why) = reason_tag {
                dups.push(format!(
                    "提示：同仓已有未关闭所有者项 [{}] {}（{}）",
                    existing.id,
                    clip_chars(existing_ask, 36),
                    why
                ));
                if dups.len() >= 2 {
                    break;
                }
            }
        }

        let init_state = if kind == "direction" {
            "active"
        } else {
            "attention"
        };
        let q_item = WorkItem {
            id: qid.clone(),
            title: final_title,
            repo: repo.clone(),
            repo_explicit,
            state: init_state.to_string(),
            class: work_class,
            brief,
            owner: Some(owner_info),
            created_at: now_iso.clone(),
            updated_at: now_iso.clone(),
            state_since: now_iso.clone(),
            origin: "manual".into(),
            caller: cur_caller,
            ..Default::default()
        };
        items.push(q_item);

        let mut hooked: Vec<(String, Vec<String>)> = Vec::with_capacity(target_positions.len());
        for pos in target_positions {
            let target = &mut items[pos];
            if !target.wait_on.contains(&owner_cond) {
                target.wait_on.push(owner_cond.clone());
            }
            if target.owner_ref.is_empty() {
                target.owner_ref = qid.clone();
            }
            target.defer_reason.clear();
            target.defer_until.clear();
            target.defer_streak = 0;
            target.run_defers.clear();
            target.updated_at = now_iso.clone();
            hooked.push((target.id.clone(), target.runs.clone()));
        }

        let _ = crate::owner_drop::sync_locked(&state, &mut items, None);
        let rec = reconcile_all_locked_with_prefetch(&state, &mut items, None, Some(&prefetch));
        save_raw(&state, &items)?;
        (qid, dups, hooked, rec)
    };

    let _ = emit_reconcile_events_and_dispatch(&state, &outcome);
    for (wid, w_runs) in &hooked_targets {
        crate::hook::record_action("wait_on", w_runs, Some(wid), false);
    }
    for warn in &dup_warnings {
        eprintln!("{warn}");
    }

    let items = load_raw(&state);
    let final_item = items.iter().find(|w| w.id == created_id).unwrap();
    if json_mode {
        let mut out = final_item.to_json();
        if !blocks_ids.is_empty() {
            out["blocking"] = json!(blocks_ids);
        }
        println!("{out}");
    } else {
        let ask_disp = final_item
            .owner
            .as_ref()
            .map(|o| o.ask.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(&final_item.title);
        let block_suffix = if blocks_ids.is_empty() {
            String::new()
        } else {
            format!(" · 阻塞：{}", blocks_ids.join("、"))
        };
        println!(
            "已登记 [{}] [{}] {}（{}）{block_suffix} · 卡片：delegate work show {}",
            final_item.id,
            OwnerInfo::kind_label(&kind),
            ask_disp,
            final_item.state,
            final_item.id
        );
        println!("拍板后闭环：{}", owner_close_drop_hint(&final_item.id));
    }
    Ok(0)
}

pub(super) fn wait_cmd(args: &[String]) -> Res<i32> {
    let ParsedWaitArgs {
        positional,
        wf,
        json_mode,
        extra,
    } = parse_wait_conditions(args, true)?;
    let raw_id = positional
        .first()
        .ok_or("usage: delegate work wait <Wxx|Qxx> [--repo DIR] --after-applied <run>|--after-time <TIME>|--needs-owner nod|act|card [--brief <FILE>] [--auto -- <start-args>]")?;
    let norm = normalize_work_id(raw_id)
        .ok_or_else(|| format!("invalid work id '{raw_id}' (expected W001... / Q01...)"))?;

    let repo_update = match extra.get("--repo").and_then(|v| v.last()) {
        Some(raw) => Some(normalize_repo_arg(raw)?),
        None => None,
    };

    let needs_owner_kind = match extra.get("--needs-owner").and_then(|v| v.last()) {
        Some(raw) => {
            let k = raw.trim();
            if !NEEDS_OWNER_KINDS.contains(&k) {
                return Err(format!(
                    "invalid --needs-owner '{k}' (expected: {})",
                    NEEDS_OWNER_KINDS.join("|")
                ));
            }
            Some(k.to_string())
        }
        None => None,
    };
    let title_update = match extra.get("--title").and_then(|v| v.last()) {
        Some(raw) => {
            let t = raw.trim();
            if t.is_empty() {
                return Err("--title requires a non-empty value".into());
            }
            Some(t.to_string())
        }
        None => None,
    };
    let ask_raw = extra.get("--ask").and_then(|v| v.last()).cloned();
    let rec_raw = extra
        .get("--recommendation")
        .or_else(|| extra.get("--rec"))
        .and_then(|v| v.last())
        .cloned();
    let if_undecided_raw = extra
        .get("--if-undecided")
        .and_then(|v| v.last())
        .cloned();
    let cost_raw = extra.get("--cost").and_then(|v| v.last()).cloned();
    let drop_path_update = match extra.get("--drop-path").and_then(|v| v.last()) {
        Some(raw) => Some(crate::config::validate_relative_drop_path(raw, "--drop-path")?),
        None => None,
    };
    let class_update = match extra.get("--class").and_then(|v| v.last()) {
        Some(raw) => Some(validate_work_class(raw)?),
        None => None,
    };
    let files_update: Option<Vec<String>> = extra.get("--files").map(|raw_files| {
        let mut out = Vec::new();
        for raw in raw_files {
            for part in raw.split(',') {
                let norm = crate::fill::normalize_rel_path(part);
                if !norm.is_empty() && !norm.contains('\0') && !out.contains(&norm) {
                    out.push(norm);
                }
            }
        }
        out
    });
    let has_owner_field_updates = ask_raw.is_some()
        || rec_raw.is_some()
        || if_undecided_raw.is_some()
        || cost_raw.is_some()
        || drop_path_update.is_some();

    if !wf.clear_wait
        && !wf.clear_auto
        && wf.wait_on.is_empty()
        && wf.verify_on.is_empty()
        && wf.needs_verify.is_none()
        && wf.brief.is_none()
        && !wf.auto
        && !extra.contains_key("--artifact")
        && repo_update.is_none()
        && class_update.is_none()
        && files_update.is_none()
        && title_update.is_none()
        && needs_owner_kind.is_none()
        && !has_owner_field_updates
    {
        return Err("work wait requires at least one condition (--title / --repo / --class / --files / --after-applied / --after-delivered / --after-work / --wait-owner / --needs-owner / --after-time / --needs-verify / --verify-on / --brief / --ask / --recommendation / --if-undecided / --cost / --drop-path / --no-auto / --clear)".into());
    }

    let recorded_wait_on = !wf.wait_on.is_empty() || needs_owner_kind.is_some();
    let state = state_dir();
    touch_caller_session();
    let cur_caller = caller();
    let now_iso = iso();
    let wait_prefetch = {
        let existing = load_raw(&state);
        let target_repo = repo_update
            .as_deref()
            .or_else(|| {
                existing
                    .iter()
                    .find(|w| w.id == norm)
                    .map(|w| w.repo.as_str())
            })
            .unwrap_or("");
        let extra_conds: Vec<(&str, &str)> = wf
            .wait_on
            .iter()
            .chain(wf.verify_on.iter())
            .map(|c| (target_repo, c.as_str()))
            .collect();
        prefetch_reconcile_conditions(&state, &existing, &extra_conds)
    };
    let (created_owner_id, outcome) = {
        let _guard = crate::locks::acquire_state(&state).map_err(|e| e.to_string())?;
        let mut items = load_raw(&state);
        let _ = migrate_legacy_locked(&state, &mut items);
        let Some(pos) = items.iter().position(|w| w.id == norm) else {
            return Err(format!(
                "work item '{norm}' not found (list with: delegate work --all)"
            ));
        };
        if items[pos].state == "done" {
            return Err(format!("work item '{norm}' is already done"));
        }
        if !wf.wait_on.is_empty() && has_work_cycle(&items, &norm, &wf.wait_on) {
            return Err(format!("dependency cycle detected when updating '{norm}'"));
        }
        let repo = repo_update
            .clone()
            .unwrap_or_else(|| items[pos].repo.clone());
        let repo_explicit = repo_update.is_some() || items[pos].repo_explicit;
        let target_title = items[pos].title.clone();
        let brief_eff = wf
            .brief
            .clone()
            .unwrap_or_else(|| items[pos].brief.clone());
        let ad = if wf.auto {
            Some(build_auto_dispatch(
                &brief_eff,
                &wf.start_args,
                &repo,
                repo_explicit,
            )?)
        } else {
            None
        };

        let mut extra_wait_on: Vec<String> = Vec::new();
        let mut extra_owner_ref: Option<String> = None;
        let created_q = if let Some(ref kind) = needs_owner_kind {
            if items[pos].owner.is_some() {
                return Err("--needs-owner cannot be used on an owner item".into());
            }
            let validated = validate_owner_fields(
                ask_raw.as_deref(),
                rec_raw.as_deref(),
                if_undecided_raw.as_deref(),
                cost_raw.as_deref(),
                Some(target_title.as_str()),
            )?;
            let qid = next_owner_id(&items, kind);
            let q_item = WorkItem {
                id: qid.clone(),
                title: target_title,
                repo: repo.clone(),
                repo_explicit,
                state: "attention".to_string(),
                owner: Some(OwnerInfo {
                    kind: kind.clone(),
                    ask: validated.ask,
                    recommendation: validated.recommendation,
                    if_undecided: validated.if_undecided,
                    cost: validated.cost,
                    drop_path: drop_path_update.clone().unwrap_or_default(),
                    last_drop_hint: String::new(),
                }),
                created_at: now_iso.clone(),
                updated_at: now_iso.clone(),
                state_since: now_iso.clone(),
                origin: "manual".into(),
                ..Default::default()
            };
            items.push(q_item);
            extra_wait_on.push(format!("owner:{qid}"));
            extra_owner_ref = Some(qid.clone());
            Some(qid)
        } else {
            let old_title_trimmed = target_title.trim().to_string();
            let old_ask_trimmed = items[pos]
                .owner
                .as_ref()
                .map(|o| o.ask.trim().to_string())
                .unwrap_or_default();
            let title_derived_from_ask = !old_ask_trimmed.is_empty()
                && (old_title_trimmed == old_ask_trimmed
                    || old_title_trimmed == clip_chars(&old_ask_trimmed, 60));
            let mut sync_title_from_ask: Option<String> = None;
            if let Some(ref new_t) = title_update {
                if let Some(ref ow) = items[pos].owner {
                    let eff_ask = ask_raw.as_deref().map(str::trim).unwrap_or(ow.ask.trim());
                    if ow.kind != "direction" && !eff_ask.is_empty() && new_t == eff_ask {
                        return Err("--ask 须写具体问句，不能直接等于标题".into());
                    }
                }
            }
            if has_owner_field_updates {
                let Some(ow) = items[pos].owner.as_mut() else {
                    return Err("--ask / --recommendation / --if-undecided / --cost / --drop-path 仅用于所有者事项（Q/D）或配合 --needs-owner 使用".into());
                };
                if let Some(ref raw) = ask_raw {
                    let v = raw.trim();
                    if v.is_empty() {
                        return Err("--ask requires a non-empty question".into());
                    }
                    if ow.kind != "direction" {
                        if let Some(ref new_t) = title_update {
                            if v == new_t.as_str() {
                                return Err("--ask 须写具体问句，不能直接等于标题".into());
                            }
                        } else if title_derived_from_ask {
                            sync_title_from_ask = Some(clip_chars(v, 60));
                        } else if v == old_title_trimmed.as_str() {
                            return Err("--ask 须写具体问句，不能直接等于标题".into());
                        }
                    }
                    ow.ask = v.to_string();
                }
                if let Some(ref raw) = rec_raw {
                    let v = raw.trim();
                    if v.is_empty() {
                        return Err("--recommendation requires a non-empty value".into());
                    }
                    ow.recommendation = v.to_string();
                }
                if let Some(ref raw) = if_undecided_raw {
                    let v = raw.trim();
                    if v.is_empty() {
                        return Err("--if-undecided requires a non-empty value".into());
                    }
                    ow.if_undecided = v.to_string();
                }
                if let Some(ref raw) = cost_raw {
                    let v = raw.trim();
                    if v.is_empty() {
                        return Err("--cost requires a non-empty value".into());
                    }
                    ow.cost = v.to_string();
                }
                if let Some(ref dp) = drop_path_update {
                    ow.drop_path = dp.clone();
                }
            }
            if let Some(new_t) = title_update {
                items[pos].title = new_t;
            } else if let Some(synced_t) = sync_title_from_ask {
                items[pos].title = synced_t;
            }
            None
        };

        let item = &mut items[pos];
        if wf.clear_wait {
            item.wait_on.clear();
        }
        if wf.clear_auto {
            item.auto_dispatch = None;
        }
        for c in wf.wait_on.iter().chain(extra_wait_on.iter()) {
            if !item.wait_on.contains(c) {
                item.wait_on.push(c.clone());
            }
        }
        for c in &wf.verify_on {
            if !item.verify_on.contains(c) {
                item.verify_on.push(c.clone());
            }
        }
        if let Some(nv) = wf.needs_verify {
            item.needs_verify = nv;
        }
        if let Some(oref) = wf.owner_ref.or(extra_owner_ref) {
            item.owner_ref = oref;
        }
        if let Some(b) = wf.brief {
            item.brief = b;
        }
        if let Some(cls) = class_update {
            item.class = cls;
        }
        if let Some(fs_list) = files_update {
            item.files = fs_list;
        }
        if let Some(a) = ad {
            item.auto_dispatch = Some(a);
        }
        if let Some(new_repo) = repo_update {
            item.repo = new_repo.clone();
            item.repo_explicit = true;
            item.repos.retain(|r| r != &new_repo);
            if let Some(existing_ad) = item.auto_dispatch.as_mut() {
                if !existing_ad.runs_dir.is_empty()
                    && !existing_ad.repo.is_empty()
                    && path_is_inside(&existing_ad.runs_dir, &existing_ad.repo)
                    && !path_is_inside(&existing_ad.runs_dir, &new_repo)
                {
                    existing_ad.runs_dir.clear();
                }
                existing_ad.repo = new_repo.clone();
                existing_ad.cwd = new_repo;
            }
        }
        if let Some(arts) = extra.get("--artifact") {
            for p in arts {
                if !p.trim().is_empty() && !item.artifacts.iter().any(|x| x.path == p.trim()) {
                    item.artifacts.push(ArtifactItem {
                        path: p.trim().to_string(),
                        source_run: String::new(),
                        added_at: now_iso.clone(),
                        note: String::new(),
                    });
                }
            }
        }
        if !item.wait_on.is_empty() {
            item.defer_streak = 0;
            item.set_state("blocked", &now_iso);
        } else if wf.clear_wait && item.state == "blocked" {
            let next_st = if item.enters_verify_without_runs() {
                "verify"
            } else {
                "ready"
            };
            item.set_state(next_st, &now_iso);
        }
        if let Some(c) = cur_caller {
            item.caller = c;
        }
        item.updated_at = now_iso;

        let _ = crate::owner_drop::sync_locked(&state, &mut items, None);
        let rec = reconcile_all_locked_with_prefetch(&state, &mut items, None, Some(&wait_prefetch));
        save_raw(&state, &items)?;
        (created_q, rec)
    };

    let _ = emit_reconcile_events_and_dispatch(&state, &outcome);
    let items = load_raw(&state);
    let updated = items.iter().find(|w| w.id == norm).unwrap();
    if recorded_wait_on {
        crate::hook::record_action("wait_on", &updated.runs, Some(&updated.id), false);
    }
    let now_epoch = epoch() as i64;
    if json_mode {
        println!("{}", updated.to_json());
    } else {
        let owner_note = created_owner_id
            .as_ref()
            .map(|qid| format!("（已建所有者项 [{qid}]）"))
            .unwrap_or_default();
        println!(
            "已更新 [{}] {} · 状态：{} · {}{}（卡片：delegate work show {}）",
            updated.id,
            updated.title,
            updated.state,
            focus_for_item(updated, &items, &state, now_epoch),
            owner_note,
            updated.id
        );
    }
    Ok(0)
}

