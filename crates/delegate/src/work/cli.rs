use super::*;

// ---------------------------------------------------------------------------
// Cycle check for `work_closed:<Wxx>` / `work_applied:<Wxx>` / `owner:<Qxx>`
// ---------------------------------------------------------------------------

pub(super) fn has_work_cycle(items: &[WorkItem], from_id: &str, new_wait_on: &[String]) -> bool {
    let extract_dep = |c: &str| -> Option<String> {
        c.strip_prefix("work_closed:")
            .or_else(|| c.strip_prefix("work_applied:"))
            .or_else(|| c.strip_prefix("owner:"))
            .and_then(normalize_work_id)
    };
    let mut adj: HashMap<String, Vec<String>> = HashMap::new();
    for item in items {
        let deps: Vec<String> = item
            .wait_on
            .iter()
            .filter_map(|c| extract_dep(c))
            .collect();
        adj.insert(item.id.clone(), deps);
    }
    let added: Vec<String> = new_wait_on
        .iter()
        .filter_map(|c| extract_dep(c))
        .collect();
    adj.entry(from_id.to_string()).or_default().extend(added.clone());

    let mut stack = added;
    let mut visited = HashSet::new();
    while let Some(cur) = stack.pop() {
        if cur == from_id {
            return true;
        }
        if !visited.insert(cur.clone()) {
            continue;
        }
        if let Some(nexts) = adj.get(&cur) {
            for n in nexts {
                stack.push(n.clone());
            }
        }
    }
    false
}

// ---------------------------------------------------------------------------
// CLI: `delegate work ...`
// ---------------------------------------------------------------------------

pub fn command(args: &[String]) -> Res<i32> {
    let Some((first, rest)) = args.split_first() else {
        return list_cmd(&[]);
    };
    if first.starts_with('-') {
        return list_cmd(args);
    }
    match first.as_str() {
        "list" | "ls" => list_cmd(rest),
        "show" => show_cmd(rest),
        "add" | "new" => add_cmd(rest),
        "ask" => ask_cmd(rest),
        "wait" => wait_cmd(rest),
        "close" => close_cmd(rest),
        "reopen" => reopen_cmd(rest),
        "drop" => drop_cmd(rest),
        "defer" => defer_cmd(rest),
        "claim" => claim_cmd(rest),
        "unclaim" => unclaim_cmd(rest),
        "ack-drop" => ack_drop_cmd(rest),
        "import-md" => import_md_cmd(rest),
        "import-dag" => import_dag_cmd(rest),
        other => {
            let mut msg = format!(
                "unknown work subcommand: '{other}' (expected: list, show, add, ask, wait, close, reopen, drop, defer, claim, unclaim, ack-drop, import-md, import-dag)"
            );
            if matches!(other, "answer" | "decide" | "approve" | "reject") {
                msg.push_str(
                    "；闭环所有者事项请用 delegate work close <Qxx> --evidence \"所有者：…\"（否决用 delegate work drop <Qxx> --reason \"…\"）",
                );
            }
            Err(msg)
        }
    }
}

fn list_cmd(args: &[String]) -> Res<i32> {
    let mut show_all = false;
    let mut owner_only = false;
    let mut rebuild = false;
    let mut state_filter: Option<String> = None;
    let mut repo_filter: Option<String> = None;
    let mut json_mode = crate::output::json_enabled();

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let (key, inline) = a
            .split_once('=')
            .map_or((a.as_str(), None), |(k, v)| (k, Some(v)));
        match key {
            "--all" => show_all = true,
            "--owner" => owner_only = true,
            "--rebuild" => rebuild = true,
            "--json" => json_mode = true,
            "--state" => {
                let v = match inline {
                    Some(v) => v.to_string(),
                    None => {
                        i += 1;
                        args.get(i)
                            .cloned()
                            .ok_or("argument --state: expected one argument")?
                    }
                };
                if !STATES.contains(&v.as_str()) {
                    return Err(format!(
                        "invalid state '{v}' (expected: {})",
                        STATES.join("|")
                    ));
                }
                state_filter = Some(v);
            }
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
                repo_filter = Some(v);
            }
            _ => {
                return Err(unrecognized_arg(
                    a,
                    &["--all", "--owner", "--rebuild", "--json", "--state", "--repo"],
                    "delegate work [list] [--owner] [--all] [--state ST] [--repo NAME] [--rebuild] [--json]",
                ));
            }
        }
        i += 1;
    }

    let state = state_dir();
    let items = if rebuild {
        // Force migration + full reconcile pass
        let _ = fs::remove_file(work_migrations_path(&state));
        load_synced_in(&state).unwrap_or_else(|_| load_raw(&state))
    } else {
        load_readonly_in(&state)
    };
    let now_epoch = epoch() as i64;

    if owner_only {
        return render_owner_list(&items, &state, now_epoch, show_all, state_filter.as_deref(), repo_filter.as_deref(), json_mode);
    }

    let visible_runs = visible_runs_for_work(&items, &state, now_epoch);
    let eta_model = crate::speed::load_or_refresh_eta_model_in(&state, now_epoch, true);
    let eta_ctx = crate::eta::LiveContext::capture(&state, now_epoch, &visible_runs);
    let view = build_unified_work_view(
        items,
        &state,
        now_epoch,
        repo_filter.as_deref(),
        &eta_model,
        &eta_ctx,
        false,
    );
    let UnifiedWorkView {
        items,
        all_rows,
        counts,
        work_pulse,
        dag_eta,
        ephemeral_etas,
        ..
    } = view;
    let item_eta_by_id: HashMap<&str, &crate::eta::WorkItemEta> = dag_eta
        .as_ref()
        .map(|d| d.items.iter().map(|ie| (ie.id.as_str(), ie)).collect())
        .unwrap_or_default();

    let mut visible: Vec<&TableRow> = all_rows
        .iter()
        .filter(|r| {
            if let Some(sf) = &state_filter {
                return &r.state == sf;
            }
            if show_all {
                return r.state != "done";
            }
            r.is_claimed
                || matches!(r.state.as_str(), "attention" | "ready" | "verify" | "active")
        })
        .collect();
    visible.sort_by(|a, b| {
        state_priority(&a.state)
            .cmp(&state_priority(&b.state))
            .then_with(|| a.id.cmp(&b.id))
    });

    let drop_snap = crate::owner_drop::inspect_readonly(&state, &items, None);
    let filtered_drops: Vec<&crate::owner_drop::PendingDrop> = drop_snap
        .pending
        .iter()
        .filter(|d| match repo_filter.as_deref() {
            Some(rf) => d.repo_label == rf || d.repo == rf,
            None => true,
        })
        .collect();

    if json_mode {
        for r in &visible {
            if r.is_ephemeral {
                let mut obj = json!({
                    "id": r.id,
                    "repo": r.repo,
                    "title": r.title,
                    "state": r.state,
                    "focus": r.focus,
                    "next": r.next,
                    "ephemeral": true,
                    "run": r.run_id,
                });
                if let Some(re) = ephemeral_etas.get(&r.run_id) {
                    obj["eta"] = re.to_json();
                }
                println!("{obj}");
            } else if let Some(w) = items.iter().find(|w| w.id == r.id) {
                let mut obj = w.to_json();
                obj["repoLabel"] = json!(r.repo);
                obj["focus"] = json!(r.focus);
                obj["next"] = json!(r.next);
                if let Some((note, at, _)) = w.active_claim_for_latest_or_item(now_epoch) {
                    obj["claimed"] = json!(true);
                    obj["claimLabel"] = json!(active_claim_label(note, at, now_epoch));
                }
                if let Some(ie) = item_eta_by_id.get(w.id.as_str()) {
                    obj["eta"] = ie.to_json();
                }
                println!("{obj}");
            }
        }
        let mut ws = json!({
            "attention": counts.get("attention").copied().unwrap_or(0),
            "ready": counts.get("ready").copied().unwrap_or(0),
            "verify": counts.get("verify").copied().unwrap_or(0),
            "active": counts.get("active").copied().unwrap_or(0),
            "blocked": counts.get("blocked").copied().unwrap_or(0),
            "deferred": counts.get("deferred").copied().unwrap_or(0),
            "claimed": counts.get("claimed").copied().unwrap_or(0),
            "done": counts.get("done").copied().unwrap_or(0),
            "ownerPending": counts.get("owner_pending").copied().unwrap_or(0),
            "ownerOpen": work_pulse.owner_open,
            "activePool": work_pulse.active_pool,
            "waitingDep": work_pulse.waiting_dep,
            "timed": work_pulse.timed,
        });
        if let Some(ref dag) = dag_eta {
            ws["eta"] = dag.to_json();
        }
        if !filtered_drops.is_empty() {
            ws["ownerDrops"] = json!(filtered_drops
                .iter()
                .map(|d| d.to_json())
                .collect::<Vec<_>>());
        }
        println!("{}", json!({"workSummary": ws}));
        return Ok(0);
    }

    let term_w = detect_terminal_width();
    println!(
        "{}",
        render_layer0_summary_with_pulse(&counts, Some(&work_pulse), dag_eta.as_ref())
    );
    if visible.is_empty() {
        println!("（当前无待处理项）");
    } else {
        for r in &visible {
            println!("{}", format_table_row_with_width(r, term_w));
        }
    }
    if !filtered_drops.is_empty() {
        let preview = filtered_drops
            .iter()
            .take(3)
            .map(|d| {
                let sz = crate::owner_drop::format_size_human(d.size);
                if !d.matched_ids.is_empty() {
                    format!(
                        "[{}] {}（{}，可能对应 {}）",
                        d.repo_label,
                        d.rel_path,
                        sz,
                        d.matched_ids.join("/")
                    )
                } else {
                    format!("[{}] {}（{}）", d.repo_label, d.rel_path, sz)
                }
            })
            .collect::<Vec<_>>()
            .join(" · ");
        let extra_cnt = filtered_drops.len().saturating_sub(3);
        let more = if extra_cnt > 0 {
            format!(" 等共 {} 个", filtered_drops.len())
        } else {
            String::new()
        };
        println!(
            "交接目录新投递：{preview}{more}（确认无关：delegate work ack-drop <路径|--all>）"
        );
    }
    if !show_all && state_filter.is_none() {
        let b_cnt = counts.get("blocked").copied().unwrap_or(0);
        let d_cnt = counts.get("deferred").copied().unwrap_or(0);
        if b_cnt > 0 || d_cnt > 0 {
            println!("已折叠：等待 {b_cnt} · 暂缓 {d_cnt}（查看全部：delegate work --all）");
        }
    }
    let done_cnt = counts.get("done").copied().unwrap_or(0);
    let done_hint = if done_cnt > 0 {
        format!(" · 已关闭 {done_cnt}：delegate work --state done")
    } else {
        String::new()
    };
    println!("卡片：delegate work show <ID> · 全部：delegate work --all{done_hint}");
    Ok(0)
}


fn show_cmd(args: &[String]) -> Res<i32> {
    let mut json_mode = crate::output::json_enabled();
    let mut target: Option<String> = None;
    for a in args {
        if a == "--json" {
            json_mode = true;
        } else if a.starts_with('-') {
            return Err(unrecognized_arg(
                a,
                &["--json"],
                "delegate work show <Wxx|Qxx|Dxxx|R:id> [--json]",
            ));
        } else if target.is_none() {
            target = Some(a.clone());
        } else {
            return Err(format!("unexpected positional argument: {a}"));
        }
    }
    let raw = target.ok_or("usage: delegate work show <Wxx|R:run> [--json]")?;
    let state = state_dir();
    let items = load_readonly_in(&state);
    let now_epoch = epoch() as i64;

    if let Some(norm) = normalize_work_id(&raw) {
        let Some(item) = items.iter().find(|w| w.id == norm) else {
            return Err(format!(
                "work item '{norm}' not found (list with: delegate work --all)"
            ));
        };
        let dag_eta = if item.owner.is_none() && item.state != "done" {
            let mut visible_runs: Vec<PathBuf> = Vec::new();
            for w in &items {
                if w.state != "done" {
                    for p in w.run_dirs.values() {
                        let pb = PathBuf::from(p);
                        if !visible_runs.contains(&pb) {
                            visible_runs.push(pb);
                        }
                    }
                }
            }
            let eta_model = crate::speed::load_or_refresh_eta_model_in(&state, now_epoch, true);
            let eta_ctx = crate::eta::LiveContext::capture(&state, now_epoch, &visible_runs);
            Some(crate::eta::estimate_work_dag_in(&items, None, &eta_model, &eta_ctx))
        } else {
            None
        };
        if json_mode {
            let mut obj = item.to_json();
            obj["focus"] = json!(focus_for_item(item, &items, &state, now_epoch));
            obj["next"] = json!(next_action_for(item, &items, &state));
            if let Some(ref dag) = dag_eta {
                if let Some(ie) = dag.items.iter().find(|x| x.id == item.id) {
                    let mut eta_val = ie.to_json();
                    if ie.upstream_path.len() > 1 {
                        let by_id: HashMap<&str, &crate::eta::WorkItemEta> =
                            dag.items.iter().map(|x| (x.id.as_str(), x)).collect();
                        let breakdown: Vec<Value> = ie
                            .upstream_path
                            .iter()
                            .map(|uid| {
                                if let Some(ue) = by_id.get(uid.as_str()) {
                                    json!({
                                        "id": ue.id,
                                        "title": ue.title,
                                        "state": ue.state,
                                        "shortText": ue.short_text,
                                        "devP50Sec": crate::speed::round2(ue.dev_p50_sec),
                                        "devP75Sec": crate::speed::round2(ue.dev_p75_sec),
                                    })
                                } else {
                                    json!({"id": uid})
                                }
                            })
                            .collect();
                        eta_val["upstreamBreakdown"] = json!(breakdown);
                    }
                    obj["eta"] = eta_val;
                }
            }
            obj["waitOnStatus"] = json!(item
                .wait_on
                .iter()
                .map(|c| {
                    let ev = evaluate_condition(c, item, &items, &state, now_epoch);
                    json!({
                        "condition": ev.raw,
                        "satisfied": ev.satisfied,
                        "detail": ev.detail,
                        "pointer": ev.pointer,
                    })
                })
                .collect::<Vec<_>>());
            if !item.verify_on.is_empty() {
                obj["verifyOnStatus"] = json!(item
                    .verify_on
                    .iter()
                    .map(|c| {
                        let ev = evaluate_condition(c, item, &items, &state, now_epoch);
                        json!({
                            "condition": ev.raw,
                            "satisfied": ev.satisfied,
                            "detail": ev.detail,
                            "pointer": ev.pointer,
                        })
                    })
                    .collect::<Vec<_>>());
            }
            println!("{obj}");
        } else {
            println!("{}", render_card_with_eta(item, &items, &state, now_epoch, dag_eta.as_ref()));
        }
        return Ok(0);
    }

    // Support `R:<ref>`, full run id, or unique run prefix
    let rdir = resolve_run_ref_checked(&raw, &state)?;
    let mut st = runs::status(&rdir);
    let eta_model = crate::speed::load_or_refresh_eta_model_in(&state, now_epoch, true);
    let eta_ctx = crate::eta::LiveContext::capture(&state, now_epoch, std::slice::from_ref(&rdir));
    crate::eta::overlay_status_eta(&mut st, &rdir, &eta_model, &eta_ctx);
    if json_mode {
        println!("{st}");
    } else {
        println!("{}", crate::output::human_detail(&rdir, &st));
    }
    Ok(0)
}

pub(super) struct WaitFlags {
    pub(super) wait_on: Vec<String>,
    pub(super) verify_on: Vec<String>,
    pub(super) needs_verify: Option<bool>,
    pub(super) owner_ref: Option<String>,
    pub(super) brief: Option<String>,
    pub(super) auto: bool,
    pub(super) clear_auto: bool,
    pub(super) start_args: Vec<String>,
    pub(super) clear_wait: bool,
}

pub(super) fn normalize_verify_condition(raw: &str) -> Res<String> {
    if raw.contains(['\n', '\r', '\0']) {
        return Err(format!(
            "invalid --verify-on {:?} (must be single-line without control characters)",
            raw
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("--verify-on requires a non-empty condition".into());
    }
    if trimmed.starts_with("cmd:") {
        return Err(
            "--verify-on does not support cmd: (supported: run_applied:<run>, work_applied:<Wxx>, work_closed:<Wxx>, owner:<Qxx>, commit_exists:<sha>, human:<text>)"
                .into(),
        );
    }
    if let Some(run_ref) = trimmed.strip_prefix("run_applied:") {
        let r = validate_run_ref(run_ref, "--verify-on run_applied:")?;
        return Ok(format!("run_applied:{r}"));
    }
    if let Some(wid) = trimmed.strip_prefix("work_applied:") {
        let norm = normalize_work_id(wid)
            .ok_or_else(|| format!("invalid work id in --verify-on: '{wid}'"))?;
        return Ok(format!("work_applied:{norm}"));
    }
    if let Some(wid) = trimmed.strip_prefix("work_closed:") {
        let norm = normalize_work_id(wid)
            .ok_or_else(|| format!("invalid work id in --verify-on: '{wid}'"))?;
        return Ok(format!("work_closed:{norm}"));
    }
    if let Some(oref) = trimmed.strip_prefix("owner:") {
        let norm = validate_owner_ref(oref, "--verify-on owner:")?;
        return Ok(format!("owner:{norm}"));
    }
    if let Some(sha) = trimmed.strip_prefix("commit_exists:") {
        let s_clean = sha.trim();
        if s_clean.len() < 4
            || s_clean.len() > 40
            || !s_clean.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(format!(
                "invalid commit sha in --verify-on '{trimmed}' (expected 4..=40 hex chars)"
            ));
        }
        return Ok(format!("commit_exists:{}", s_clean.to_ascii_lowercase()));
    }
    if let Some(text) = trimmed.strip_prefix("human:") {
        let t = text.trim();
        if t.is_empty() {
            return Err("invalid --verify-on 'human:' (requires non-empty description)".into());
        }
        return Ok(format!("human:{t}"));
    }
    Err(format!(
        "invalid --verify-on '{trimmed}' (supported: run_applied:<run>, work_applied:<Wxx>, work_closed:<Wxx>, owner:<Qxx>, commit_exists:<sha>, human:<text>)"
    ))
}

pub(super) fn matches_owner_wait_keyword(title: &str, done_when: &str) -> bool {
    OWNER_WAIT_KEYWORDS
        .iter()
        .any(|kw| title.contains(kw) || done_when.contains(kw))
}

pub(super) struct ParsedWaitArgs {
    pub(super) positional: Vec<String>,
    pub(super) wf: WaitFlags,
    pub(super) json_mode: bool,
    pub(super) extra: HashMap<String, Vec<String>>,
}

pub(super) fn parse_wait_conditions(args: &[String], allow_clear: bool) -> Res<ParsedWaitArgs> {
    let mut positional = Vec::new();
    let mut json_mode = crate::output::json_enabled();
    let mut wf = WaitFlags {
        wait_on: Vec::new(),
        verify_on: Vec::new(),
        needs_verify: None,
        owner_ref: None,
        brief: None,
        auto: false,
        clear_auto: false,
        start_args: Vec::new(),
        clear_wait: false,
    };
    let mut extra: HashMap<String, Vec<String>> = HashMap::new();
    let now_epoch = epoch() as i64;

    let mut i = 0;
    let mut after_dd = false;
    while i < args.len() {
        let a = &args[i];
        if after_dd {
            wf.start_args.push(a.clone());
            i += 1;
            continue;
        }
        if a == "--" {
            after_dd = true;
            i += 1;
            continue;
        }
        let (key, inline) = if a.starts_with("--") {
            a.split_once('=')
                .map_or((a.as_str(), None), |(k, v)| (k, Some(v)))
        } else {
            (a.as_str(), None)
        };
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
            "--auto" => wf.auto = true,
            "--no-auto" if allow_clear => wf.clear_auto = true,
            "--needs-verify" => wf.needs_verify = Some(true),
            "--no-needs-verify" if allow_clear => wf.needs_verify = Some(false),
            "--clear" if allow_clear => wf.clear_wait = true,
            "--brief" | "--prompt-file" => {
                wf.brief = Some(take_val(key, &mut i)?);
            }
            "--after-applied" => {
                let raw = take_val(key, &mut i)?;
                if raw.contains(['\n', '\r', '\0']) {
                    return Err(format!(
                        "invalid value in --after-applied: {:?} (must not contain newlines)",
                        raw
                    ));
                }
                let mut added = 0usize;
                for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    if let Some(wid) = part.strip_prefix("work_applied:") {
                        let norm = normalize_work_id(wid)
                            .ok_or_else(|| format!("invalid work id in --after-applied: '{part}'"))?;
                        wf.wait_on.push(format!("work_applied:{norm}"));
                    } else if parse_prefixed_num(part, 'W', 'w').is_some() {
                        let norm = normalize_work_id(part).unwrap();
                        wf.wait_on.push(format!("work_applied:{norm}"));
                    } else {
                        let r = validate_run_ref(part, "--after-applied")?;
                        wf.wait_on.push(format!("run_applied:{r}"));
                    }
                    added += 1;
                }
                if added == 0 {
                    return Err("--after-applied requires a non-empty run id or work id".into());
                }
            }
            "--after-delivered" => {
                let raw = take_val(key, &mut i)?;
                if raw.contains(['\n', '\r', '\0']) {
                    return Err(format!(
                        "invalid value in --after-delivered: {:?} (must not contain newlines)",
                        raw
                    ));
                }
                let mut added = 0usize;
                for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    let r = validate_run_ref(part, "--after-delivered")?;
                    wf.wait_on.push(format!("run_delivered:{r}"));
                    added += 1;
                }
                if added == 0 {
                    return Err("--after-delivered requires a non-empty run id".into());
                }
            }
            "--after-work" => {
                let raw = take_val(key, &mut i)?;
                if raw.contains(['\n', '\r', '\0']) {
                    return Err(format!(
                        "invalid value in --after-work: {:?} (must not contain newlines)",
                        raw
                    ));
                }
                let mut added = 0usize;
                for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    let norm = normalize_work_id(part)
                        .ok_or_else(|| format!("invalid work id in --after-work: '{part}'"))?;
                    wf.wait_on.push(format!("work_closed:{norm}"));
                    added += 1;
                }
                if added == 0 {
                    return Err("--after-work requires a non-empty work id".into());
                }
            }
            "--wait-owner" => {
                let raw = take_val(key, &mut i)?;
                let norm = validate_owner_ref(&raw, "--wait-owner")?;
                wf.owner_ref = Some(norm.clone());
                wf.wait_on.push(format!("owner:{norm}"));
            }
            "--after-time" => {
                let raw = take_val(key, &mut i)?;
                let iso_ts = parse_time_spec(&raw, now_epoch)?;
                wf.wait_on.push(format!("after_time:{iso_ts}"));
            }
            "--verify-on" => {
                let raw = take_val(key, &mut i)?;
                let cond = normalize_verify_condition(&raw)?;
                if !wf.verify_on.contains(&cond) {
                    wf.verify_on.push(cond);
                }
            }
            "--title" if allow_clear => {
                let raw = take_val(key, &mut i)?;
                extra.entry(key.to_string()).or_default().push(raw);
            }
            "--needs-owner"
            | "--class"
            | "--files"
            | "--done-when"
            | "--repo"
            | "--artifact"
            | "--followup"
            | "--run"
            | "--owner-kind"
            | "--qid"
            | "--id"
            | "--ask"
            | "--recommendation"
            | "--rec"
            | "--if-undecided"
            | "--cost"
            | "--drop-path" => {
                let raw = take_val(key, &mut i)?;
                extra.entry(key.to_string()).or_default().push(raw);
            }
            other if other.starts_with('-') => {
                let mut valid = vec![
                    "--json",
                    "--auto",
                    "--needs-verify",
                    "--brief",
                    "--prompt-file",
                    "--after-applied",
                    "--after-delivered",
                    "--after-work",
                    "--wait-owner",
                    "--after-time",
                    "--verify-on",
                    "--needs-owner",
                    "--class",
                    "--files",
                    "--done-when",
                    "--repo",
                    "--artifact",
                    "--followup",
                    "--run",
                    "--owner-kind",
                    "--qid",
                    "--id",
                    "--ask",
                    "--recommendation",
                    "--rec",
                    "--if-undecided",
                    "--cost",
                    "--drop-path",
                ];
                let usage = if allow_clear {
                    valid.extend_from_slice(&["--title", "--no-needs-verify", "--no-auto", "--clear"]);
                    "delegate work wait <Wxx|Qxx|Dxxx> [--title TEXT] [--repo DIR] [--class C] [--files P] [--after-applied X] [--after-work W] [--wait-owner Q] [--needs-owner K] [--drop-path P] [--brief FILE] [--no-auto] [--clear] [--json]"
                } else {
                    "delegate work add \"<title>\" [--repo DIR] [--class C] [--files P] [--done-when TEXT] [--brief FILE] [--after-applied X] [--needs-owner K] [--drop-path P] [--json]"
                };
                return Err(unrecognized_arg(a, &valid, usage));
            }
            other => positional.push(other.to_string()),
        }
        i += 1;
    }

    if wf.auto && wf.clear_auto {
        return Err("--auto and --no-auto cannot be combined".into());
    }

    Ok(ParsedWaitArgs {
        positional,
        wf,
        json_mode,
        extra,
    })
}

pub(super) fn build_auto_dispatch(
    brief: &str,
    start_args: &[String],
    repo: &str,
    repo_explicit: bool,
) -> Res<AutoDispatch> {
    if brief.trim().is_empty() {
        return Err("--auto requires --brief <FILE> (or --prompt-file <FILE>)".into());
    }
    let p = {
        let raw = PathBuf::from(brief);
        if raw.is_file() {
            raw
        } else if !raw.is_absolute() && !repo.is_empty() {
            let in_repo = Path::new(repo).join(&raw);
            if in_repo.is_file() {
                in_repo
            } else {
                raw
            }
        } else {
            raw
        }
    };
    if !p.is_file() {
        return Err(format!("brief/prompt file does not exist: {brief}"));
    }
    let resolved = fs::canonicalize(&p).unwrap_or(p);
    let cwd = if repo_explicit && !repo.is_empty() {
        let rp = PathBuf::from(repo);
        fs::canonicalize(&rp).unwrap_or(rp)
    } else {
        std::env::current_dir()
            .map(|d| fs::canonicalize(&d).unwrap_or(d))
            .unwrap_or_else(|_| PathBuf::from(repo))
    };
    let runs_dir = std::env::var_os("DELEGATE_RUNS")
        .or_else(|| std::env::var_os("PI_DELEGATE_RUNS"))
        .filter(|v| !v.is_empty())
        .map(|v| {
            let p = PathBuf::from(v);
            fs::canonicalize(&p).unwrap_or(p).to_string_lossy().into_owned()
        })
        .unwrap_or_default();
    Ok(AutoDispatch {
        prompt_file: resolved.to_string_lossy().into_owned(),
        start_args: start_args.to_vec(),
        cwd: cwd.to_string_lossy().into_owned(),
        repo: repo.to_string(),
        runs_dir,
        caller: caller().unwrap_or_default(),
        dispatched_run: String::new(),
    })
}

pub(super) struct ValidatedOwnerFields {
    pub(super) ask: String,
    pub(super) recommendation: String,
    pub(super) if_undecided: String,
    pub(super) cost: String,
}

pub(super) fn validate_owner_fields(
    ask_raw: Option<&str>,
    rec_raw: Option<&str>,
    if_undecided_raw: Option<&str>,
    cost_raw: Option<&str>,
    title_to_differ: Option<&str>,
) -> Res<ValidatedOwnerFields> {
    let ask = ask_raw.map(str::trim).unwrap_or("");
    let rec = rec_raw.map(str::trim).unwrap_or("");
    let if_undecided = if_undecided_raw.map(str::trim).unwrap_or("");
    let cost = cost_raw.map(str::trim).unwrap_or("");

    let mut missing = Vec::new();
    if ask.is_empty() {
        missing.push("--ask");
    }
    if rec.is_empty() {
        missing.push("--recommendation");
    }
    if if_undecided.is_empty() {
        missing.push("--if-undecided");
    }
    if cost.is_empty() {
        missing.push("--cost");
    }
    if !missing.is_empty() {
        return Err(format!(
            "所有者事项缺少必填字段：{}",
            missing.join("、")
        ));
    }
    if let Some(t) = title_to_differ.map(str::trim).filter(|t| !t.is_empty()) {
        if ask == t {
            return Err("--ask 须写具体问句，不能直接等于标题".into());
        }
    }
    Ok(ValidatedOwnerFields {
        ask: ask.to_string(),
        recommendation: rec.to_string(),
        if_undecided: if_undecided.to_string(),
        cost: cost.to_string(),
    })
}


pub(super) fn suggest_owner_kind(raw: &str) -> String {
    let low = raw.trim().to_ascii_lowercase();
    let best = OWNER_KINDS
        .iter()
        .map(|&k| (levenshtein(&low, k), k))
        .min_by_key(|&(d, _)| d);
    match best {
        Some((d, k)) if d <= 2 => format!("（你是不是想写 '{k}'？）"),
        _ => String::new(),
    }
}

