use super::*;

// ---------------------------------------------------------------------------
// Rendering: Layer 0 (summary) + Layer 1 (6-col table) + Layer 2 (card)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub(crate) struct TableRow {
    pub(super) id: String,
    pub(super) repo: String,
    pub(super) title: String,
    pub(super) state: String,
    pub(super) focus: String,
    pub(super) next: String,
    pub(super) is_ephemeral: bool,
    pub(super) run_id: String,
    pub(super) missing_class: bool,
    pub(super) is_claimed: bool,
    pub(super) is_owner_pending: bool,
}

pub(super) fn state_priority(st: &str) -> u8 {
    match st {
        "attention" => 0,
        "ready" => 1,
        "verify" => 2,
        "active" => 3,
        "blocked" => 4,
        "deferred" => 5,
        "done" => 6,
        _ => 7,
    }
}

pub(super) fn focus_for_item(item: &WorkItem, all_items: &[WorkItem], state: &Path, now_epoch: i64) -> String {
    let base = focus_for_item_core(item, all_items, state, now_epoch);
    if item.defer_streak >= 3 && item.state != "done" {
        format!("反复暂缓 · {base}")
    } else {
        base
    }
}

fn focus_for_item_core(item: &WorkItem, all_items: &[WorkItem], state: &Path, now_epoch: i64) -> String {
    if let Some((note, at, _until)) = item.active_claim_for_latest_or_item(now_epoch) {
        return active_claim_label(note, at, now_epoch);
    }
    if let Some(ow) = &item.owner {
        if item.state == "done" {
            return if item.closed_kind == "dropped" {
                format!("已否：{}", clip_chars(&item.close_reason, 20))
            } else if !item.close_evidence.is_empty() {
                format!("已定：{}", clip_chars(&item.close_evidence, 20))
            } else {
                "已定".into()
            };
        }
        let kl = OwnerInfo::kind_label(&ow.kind);
        if !ow.last_drop_hint.is_empty() {
            return format!("{kl} · {}", clip_chars(&ow.last_drop_hint, 28));
        }
        if !ow.recommendation.is_empty() {
            return format!("{kl} · 建议：{}", clip_chars(&ow.recommendation, 20));
        }
        if !ow.cost.is_empty() {
            return format!("{kl} · {}", clip_chars(&ow.cost, 20));
        }
        return format!("等所有者（{kl}）");
    }
    match item.state.as_str() {
        "active" => {
            if let Some((rid, rdir)) = latest_live_run(item, state) {
                let short = short_run_id(&rid);
                let meta = json(rdir.join("meta.json"));
                let elapsed = format_age(s(&meta, "startedAt"), now_epoch);
                let st = runs::state(&rdir);
                if st == "waiting" {
                    format!("run {short} 排队中 {elapsed}")
                } else {
                    format!("run {short} 运行中 {elapsed}")
                }
            } else {
                "推进中".into()
            }
        }
        "attention" => {
            if !item.apply_conflicts.is_empty() {
                return format!("合入中（有冲突）{}f", item.apply_conflicts.len());
            }
            if let Some((rid, rdir)) = latest_live_run(item, state) {
                let st = runs::state(&rdir);
                let meta = json(rdir.join("meta.json"));
                let sum = json(rdir.join("summary.json"));
                let is_replied = !s(&meta, "repliedAt").trim().is_empty();
                let is_adopted =
                    !s(&meta, "scoutAdoptedBy").trim().is_empty() || b(&sum, "scoutAdopted");
                if !is_replied {
                    let cm = run_conflict_markers_from_summary(&sum);
                    if !cm.is_empty() {
                        return format!("合入中（有冲突）{}f", cm.len());
                    }
                }
                if rdir.join("stall-warning.json").is_file() {
                    return format!("run {} 卡住提醒", short_run_id(&rid));
                }
                if b(&sum, "question") && !is_replied && !is_adopted {
                    return format!("run {} 提问等决定", short_run_id(&rid));
                }
                let review_v = {
                    let rf = json(rdir.join("review.json"));
                    if rf.is_object() {
                        s(&rf, "verdict").to_string()
                    } else {
                        s(&sum["review"], "verdict").to_string()
                    }
                };
                if review_v == "NEEDS_CONTROLLER" {
                    return format!("run {} 需主控审查", short_run_id(&rid));
                }
                if st == "delivered" {
                    let meta = json(rdir.join("meta.json"));
                    let files = delivered_pending_files(&rdir, &meta, &sum);
                    if files == 0 {
                        return "已收取".into();
                    }
                    let rev_tag = if review_v == "PASS" { " 审PASS" } else { "" };
                    let acc_tag = if sum["accept"]["ok"] == json!(true) {
                        " 验✓"
                    } else {
                        ""
                    };
                    return format!("待合 +{files}f{acc_tag}{rev_tag}");
                }
                if st == "answered" {
                    return format!("run {} 有新答复", short_run_id(&rid));
                }
                return format!("run {} {st}", short_run_id(&rid));
            }
            "需主控处理".into()
        }
        "blocked" => {
            for cond in &item.wait_on {
                let ev = evaluate_condition(cond, item, all_items, state, now_epoch);
                if !ev.satisfied {
                    return ev.detail;
                }
            }
            "等前置".into()
        }
        "ready" => {
            let missing_brief = item.is_unbriefed_unrun();
            if !item.wait_on.is_empty() {
                if let Some(first) = item.wait_on.first() {
                    let ev = evaluate_condition(first, item, all_items, state, now_epoch);
                    if ev.satisfied {
                        return if missing_brief {
                            format!("缺说明 · {}", ev.detail)
                        } else {
                            ev.detail
                        };
                    }
                }
            }
            let age = format_age(&item.state_since, now_epoch);
            if missing_brief {
                if age.is_empty() {
                    "缺说明".into()
                } else {
                    format!("缺说明 {age}")
                }
            } else if age.is_empty() {
                "就绪".into()
            } else {
                format!("就绪 {age}")
            }
        }
        "verify" => {
            if let Some(art) = item.artifacts.first() {
                return if item.applied {
                    format!("已合入待结项 · 未接线 {}", clip_chars(&art.path, 18))
                } else {
                    format!("未接线 {}", clip_chars(&art.path, 22))
                };
            }
            let pending = item.pending_followups();
            if pending > 0 {
                return if item.applied {
                    format!("已合入待结项 · 待办 {pending} 条")
                } else {
                    format!("待办 {pending} 条")
                };
            }
            if let Some((_, rdir)) = latest_live_run(item, state) {
                let meta = json(rdir.join("meta.json"));
                let sum = json(rdir.join("summary.json"));
                if is_zero_change_delivered(&rdir, &meta, &sum) {
                    return if !item.done_when.is_empty() {
                        format!("已收取 · 待验({})", clip_chars(&item.done_when, 12))
                    } else if let Some(human) = item.first_human_verify() {
                        format!("已收取 · 待验({})", clip_chars(human, 12))
                    } else {
                        "已收取".into()
                    };
                }
            }
            let age = format_age(&item.state_since, now_epoch);
            if item.applied {
                if !item.done_when.is_empty() {
                    format!("已合入待结项 · 待验({})", clip_chars(&item.done_when, 12))
                } else if let Some(human) = item.first_human_verify() {
                    format!("已合入待结项 · 待验({})", clip_chars(human, 12))
                } else if !age.is_empty() {
                    format!("已合入待结项 {age}")
                } else {
                    "已合入待结项".into()
                }
            } else if !item.done_when.is_empty() {
                format!("待验({})", clip_chars(&item.done_when, 16))
            } else if let Some(human) = item.first_human_verify() {
                format!("待验({})", clip_chars(human, 16))
            } else {
                format!("待闭环 {age}")
            }
        }
        "deferred" => {
            if !item.defer_until.is_empty() {
                let local_t = parse_iso_or_date_epoch(&item.defer_until)
                    .map(|ts| crate::eta::format_local_short(ts, now_epoch))
                    .unwrap_or_else(|| {
                        item.defer_until[..item.defer_until.len().min(16)].to_string()
                    });
                format!("暂缓至 {local_t}")
            } else if !item.defer_reason.is_empty() {
                clip_chars(&item.defer_reason, 20)
            } else {
                "已暂缓".into()
            }
        }
        "done" => {
            if item.closed_kind == "dropped" {
                format!("已放弃：{}", clip_chars(&item.close_reason, 18))
            } else if !item.close_evidence.is_empty() {
                format!("已完成：{}", clip_chars(&item.close_evidence, 18))
            } else {
                "已完成".into()
            }
        }
        other => other.to_string(),
    }
}

pub(super) fn next_action_for(item: &WorkItem, _all_items: &[WorkItem], state: &Path) -> String {
    if let Some(ow) = &item.owner {
        if item.state == "done" {
            return format!("work show {}", item.id);
        }
        if ow.kind == "direction" {
            return format!("work show {}", item.id);
        }
        return format!("work close {} --evidence \"所有者：…\"", item.id);
    }
    match item.state.as_str() {
        "attention" => {
            if !item.apply_conflicts.is_empty() {
                if let Some((rid, _)) = latest_live_run(item, state) {
                    return format!(
                        "解冲突后 work close {} --evidence \"…\"，或撤销后 reply {} --sync=agent \"…\"",
                        item.id, rid
                    );
                }
                if let Some(rid) = item.latest_run_id() {
                    return format!(
                        "解冲突后 work close {} --evidence \"…\"，或撤销后 reply {} --sync=agent \"…\"",
                        item.id, rid
                    );
                }
                return format!("解冲突后 work close {} --evidence \"…\"", item.id);
            }
            if let Some((rid, rdir)) = latest_live_run(item, state) {
                let st = runs::state(&rdir);
                let meta = json(rdir.join("meta.json"));
                let sum = json(rdir.join("summary.json"));
                if !is_meta_replied(&meta) && !run_conflict_markers_from_summary(&sum).is_empty() {
                    return format!(
                        "解冲突后 work close {} --evidence \"…\"，或撤销后 reply {} --sync=agent \"…\"",
                        item.id, rid
                    );
                }
                if b(&sum, "question") {
                    return format!("reply {rid} \"…\"");
                }
                if st == "delivered" {
                    if delivered_pending_files(&rdir, &meta, &sum) == 0 {
                        return format!("result {rid}");
                    }
                    return format!("apply {rid}");
                }
                if st == "answered" {
                    return format!("result {rid}");
                }
                return format!("status {rid}");
            }
            format!("work show {}", item.id)
        }
        "ready" => {
            if !item.brief.trim().is_empty() {
                format!("start --work {} --prompt-file {}", item.id, item.brief)
            } else if let Some(ad) = &item.auto_dispatch {
                format!("start --work {} --prompt-file {}", item.id, ad.prompt_file)
            } else if item.runs.is_empty() {
                format!(
                    "work wait {} --brief <文件> 或 work close {} --evidence \"…\"",
                    item.id, item.id
                )
            } else {
                format!("start --work {} \"…\"", item.id)
            }
        }
        "verify" => format!("work close {} --evidence \"…\"", item.id),
        "active" => {
            if let Some((rid, _)) = latest_live_run(item, state) {
                format!("wait {rid}")
            } else {
                "wait".into()
            }
        }
        "blocked" => {
            if item.auto_dispatch.is_some() {
                "满足后自动派".into()
            } else {
                format!("work show {}", item.id)
            }
        }
        "deferred" => format!("work show {}", item.id),
        "done" => format!("work show {}", item.id),
        _ => format!("work show {}", item.id),
    }
}

pub(super) fn short_run_id(rid: &str) -> String {
    if let Some(slug) = run_slug_part(rid) {
        if slug.chars().count() >= 4 {
            return slug.to_string();
        }
    }
    rid.to_string()
}

/// Return a pasteable, never-truncated run reference guaranteed to resolve uniquely against
/// `all_rids`: prefers the full trailing slug when unique across all live runs, otherwise the
/// complete run ID.
pub(super) fn run_ref_for_command(rid: &str, all_rids: &[String]) -> String {
    if let Some(slug) = run_slug_part(rid) {
        if slug.chars().count() >= 4 {
            let unique = all_rids
                .iter()
                .filter(|other| other.contains(slug))
                .count()
                == 1;
            if unique {
                return slug.to_string();
            }
        }
    }
    rid.to_string()
}

/// Extra metadata captured alongside each ephemeral run row for unified snapshot projection.
pub(crate) struct EphemeralRunInfo {
    pub(crate) run_dir: PathBuf,
    pub(crate) repo_path: String,
    pub(crate) started_at: String,
    pub(crate) updated_at: String,
}

/// Collect ephemeral unattached runs (not bound to any work item), folded by reply chain,
/// returning both the table rows and a map of `run_id -> EphemeralRunInfo` for lock-free ETA projection.
pub(super) fn ephemeral_run_rows_with_info(
    items: &[WorkItem],
    state: &Path,
    now_epoch: i64,
) -> (Vec<TableRow>, HashMap<String, EphemeralRunInfo>) {
    let mut attached_runs: HashSet<String> = HashSet::new();
    for w in items {
        for r in &w.runs {
            attached_runs.insert(r.clone());
        }
        if !w.note_root.is_empty() {
            attached_runs.insert(w.note_root.clone());
        }
    }

    let mut rows = Vec::new();
    let mut run_infos: HashMap<String, EphemeralRunInfo> = HashMap::new();
    let mut seen_run = HashSet::new();

    // First pass across all registered repositories: collect live run directories and machine-wide
    // run IDs so `run_ref_for_command` guarantees cross-repo uniqueness (matching
    // `resolve_run_ref_checked`, which searches every registered repository).
    let mut repo_batches: Vec<(PathBuf, Vec<PathBuf>)> = Vec::new();
    let mut all_machine_rids: Vec<String> = Vec::new();
    for (repo_root, runs_dir) in registered_repo_runs(state) {
        if !runs_dir.is_dir() {
            continue;
        }
        let mut repo_runs = Vec::new();
        if let Ok(rd) = fs::read_dir(&runs_dir) {
            for ent in rd.flatten() {
                let p = ent.path();
                if p.join("meta.json").is_file() {
                    if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                        if !name.is_empty() {
                            all_machine_rids.push(name.to_string());
                        }
                    }
                    repo_runs.push(p);
                }
            }
        }
        if repo_runs.is_empty() {
            continue;
        }
        repo_runs.sort();
        repo_batches.push((repo_root, repo_runs));
    }

    for (repo_root, repo_runs) in repo_batches {
        // Single pass: read each run's meta.json ONCE to avoid O(N^2) chain scans.
        let mut metas: Vec<(PathBuf, String, Value)> = Vec::with_capacity(repo_runs.len());
        let mut parents: HashSet<String> = HashSet::new();
        let mut adopted_scouts: HashMap<String, String> = HashMap::new();
        let mut by_id: HashMap<String, usize> = HashMap::with_capacity(repo_runs.len());
        for r in repo_runs {
            let meta = json(r.join("meta.json"));
            let rid = notes::run_id(&r, &meta);
            let p = s(&meta, "parent");
            if !p.is_empty() {
                parents.insert(p.to_string());
            }
            let sr = {
                let d = s(&meta, "scoutRun");
                if !d.is_empty() {
                    d
                } else {
                    s(&meta["scout"], "run")
                }
            };
            if !sr.is_empty() && !rid.is_empty() {
                let unanswered_scout_q =
                    b(&meta, "scoutQuestion") && s(&meta, "repliedAt").trim().is_empty();
                let map_accepted =
                    s(&meta["scout"], "status") == "accepted" || !unanswered_scout_q;
                if map_accepted && !unanswered_scout_q {
                    adopted_scouts.insert(sr.to_string(), rid.clone());
                }
            }
            let idx = metas.len();
            if !rid.is_empty() {
                by_id.insert(rid.clone(), idx);
            }
            metas.push((r, rid, meta));
        }

        let repo_path_str = repo_root.to_string_lossy().into_owned();
        let repo_label = short_repo_name(&repo_path_str).to_string();

        for (r, rid, meta) in &metas {
            if rid.is_empty() || parents.contains(rid) || !seen_run.insert(rid.clone()) {
                continue;
            }
            if !s(meta, "workId").is_empty() {
                continue;
            }
            // Fast O(chain_depth) walk using pre-loaded metas map (zero extra disk reads).
            let mut members = Vec::new();
            let mut cur_id = rid.clone();
            let mut cur_meta = meta;
            let mut visited = HashSet::new();
            let mut root_name = s(cur_meta, "name").to_string();
            while visited.insert(cur_id.clone()) {
                members.push(cur_id.clone());
                let raw_name = s(cur_meta, "name");
                if !raw_name.is_empty() {
                    root_name = notes::strip_reply_prefixes(raw_name).0.to_string();
                }
                let parent = s(cur_meta, "parent");
                if parent.is_empty() {
                    break;
                }
                if let Some(&pidx) = by_id.get(parent) {
                    cur_id = metas[pidx].1.clone();
                    cur_meta = &metas[pidx].2;
                } else {
                    members.push(parent.to_string());
                    break;
                }
            }
            let chain_name = if root_name.is_empty() {
                rid.clone()
            } else {
                root_name
            };
            if members.iter().any(|m| attached_runs.contains(m)) {
                continue;
            }
            let st = runs::state(r);
            let sum = json(r.join("summary.json"));
            let conflict_markers = run_conflict_markers_from_summary(&sum);
            let has_conflict_markers = !conflict_markers.is_empty();
            let is_applied = !has_conflict_markers
                && (r.join(".applied").exists() || r.join(".applied-cleaned").exists());
            let is_superseded = !s(meta, "supersededBy").trim().is_empty()
                || ["repliedBy", "continuedBy"].into_iter().any(|key| {
                    let cid = s(meta, key).trim();
                    !cid.is_empty()
                        && by_id.get(cid).is_none_or(|&cidx| {
                            let (cdir, _, cmeta) = &metas[cidx];
                            cdir.join(".applied").exists()
                                || !s(cmeta, "appliedAt").trim().is_empty()
                                || !matches!(
                                    runs::state(cdir).as_str(),
                                    "stopped" | "crashed" | "malformed" | "launch_failed"
                                )
                        })
                });
            let is_replied = is_superseded
                || !s(meta, "repliedAt").trim().is_empty()
                || parents.contains(rid);
            let is_adopted_scout = is_adopted_scout_run(
                rid,
                r,
                meta,
                &sum,
                adopted_scouts.get(rid).map(String::as_str),
            )
            .is_some();
            let is_question = b(&sum, "question") && !is_replied && !is_adopted_scout;

            let cmd_ref = run_ref_for_command(rid, &all_machine_rids);
            let (work_state, focus, next) = if runs::active(&st) {
                let elapsed = format_age(s(meta, "startedAt"), now_epoch);
                if r.join("stall-warning.json").is_file() {
                    (
                        "attention".to_string(),
                        format!("卡住提醒 {elapsed}"),
                        format!("status {cmd_ref}"),
                    )
                } else {
                    (
                        "active".to_string(),
                        format!(
                            "{} {elapsed}",
                            if st == "waiting" {
                                "排队中"
                            } else if st == "scouting" {
                                "探路中"
                            } else {
                                "运行中"
                            }
                        ),
                        format!("wait {cmd_ref}"),
                    )
                }
            } else if !is_replied && has_conflict_markers {
                (
                    "attention".to_string(),
                    format!("合入中（有冲突）{}f", conflict_markers.len()),
                    format!(
                        "解冲突后 work close {cmd_ref} --evidence \"…\"，或撤销后 reply {cmd_ref} --sync=agent \"…\""
                    ),
                )
            } else if is_applied || is_adopted_scout || is_superseded {
                continue;
            } else if is_question {
                (
                    "attention".to_string(),
                    "提问等决定".to_string(),
                    format!("reply {cmd_ref} \"…\""),
                )
            } else if st == "delivered" && s(meta, "mode") == "write" {
                let files = delivered_pending_files(r, meta, &sum);
                if files == 0 {
                    if !s(meta, "resultReadAt").is_empty() {
                        continue;
                    }
                    (
                        "verify".to_string(),
                        "已收取".to_string(),
                        format!("clean {cmd_ref}"),
                    )
                } else {
                    (
                        "attention".to_string(),
                        format!("待合 +{files}f"),
                        format!("apply {cmd_ref}"),
                    )
                }
            } else if st == "answered"
                && !is_replied
                && !r.join(".delivered").exists()
                && s(meta, "resultReadAt").is_empty()
            {
                (
                    "attention".to_string(),
                    "有新答复".to_string(),
                    format!("result {cmd_ref}"),
                )
            } else if matches!(
                st.as_str(),
                "rejected" | "failed" | "launch_failed" | "malformed" | "timeout" | "stalled" | "crashed"
            ) {
                if !s(meta, "resultReadAt").is_empty() || is_replied {
                    continue;
                }
                (
                    "attention".to_string(),
                    format!("异常 {st}"),
                    format!("status {cmd_ref}"),
                )
            } else {
                // Finished read-only run already read -> exits table cleanly!
                continue;
            };

            let started_at = s(meta, "startedAt").to_string();
            let updated_at = {
                let fin = s(&sum, "finishedAt");
                if !fin.is_empty() {
                    fin.to_string()
                } else {
                    started_at.clone()
                }
            };
            run_infos.insert(
                rid.clone(),
                EphemeralRunInfo {
                    run_dir: r.clone(),
                    repo_path: repo_path_str.clone(),
                    started_at,
                    updated_at,
                },
            );
            rows.push(TableRow {
                id: format!("R:{cmd_ref}"),
                repo: repo_label.clone(),
                title: chain_name,
                state: work_state,
                focus,
                next,
                is_ephemeral: true,
                run_id: rid.clone(),
                missing_class: false,
                is_claimed: false,
                is_owner_pending: false,
            });
        }
    }
    (rows, run_infos)
}

#[cfg(test)]
pub(super) fn ephemeral_run_rows(items: &[WorkItem], state: &Path, now_epoch: i64) -> Vec<TableRow> {
    ephemeral_run_rows_with_info(items, state, now_epoch).0
}

/// Embed an ETA/blocker badge (e.g. `~03:40`, `等W12(~04:30)`, `预计耗时 1.2–2.7h`, `卡所有者Q03`)
/// into the `focus` text without prematurely truncating wide-terminal text.
pub(super) fn embed_focus_eta(base: &str, state: &str, badge: &str) -> String {
    if badge.is_empty() || badge == "-" {
        return base.to_string();
    }
    if state == "blocked"
        && (badge.starts_with("卡所有者")
            || badge.starts_with("等")
            || badge.starts_with("卡主干"))
    {
        return badge.to_string();
    }
    if !matches!(state, "active" | "ready" | "attention" | "blocked") {
        return base.to_string();
    }
    if base.contains(badge) {
        return base.to_string();
    }
    if state == "attention" && badge == "卡主控" && base.contains("卡") {
        return base.to_string();
    }
    if state == "ready" && badge.starts_with("预计耗时") {
        if base.is_empty() {
            return badge.to_string();
        }
        return format!("{base}，{badge}");
    }
    if base.is_empty() {
        badge.to_string()
    } else {
        format!("{base} {badge}")
    }
}

fn char_display_width(c: char) -> usize {
    let cp = c as u32;
    if cp < 0x20 || cp == 0x7f {
        0
    } else if (0x1100..=0x115f).contains(&cp)
        || (0x2e80..=0xa4cf).contains(&cp)
        || (0xac00..=0xd7a3).contains(&cp)
        || (0xf900..=0xfaff).contains(&cp)
        || (0xfe10..=0xfe6f).contains(&cp)
        || (0xff00..=0xff60).contains(&cp)
        || (0xffe0..=0xffe6).contains(&cp)
        || (0x20000..=0x3fffd).contains(&cp)
    {
        2
    } else {
        1
    }
}

fn str_display_width(s: &str) -> usize {
    s.chars().map(char_display_width).sum()
}

fn clip_display_width(s: &str, max_w: usize) -> String {
    if str_display_width(s) <= max_w {
        return s.to_string();
    }
    if max_w == 0 {
        return String::new();
    }
    if max_w == 1 {
        return "…".to_string();
    }
    let target = max_w - 1;
    let mut out = String::new();
    let mut used = 0usize;
    for c in s.chars() {
        let cw = char_display_width(c);
        if used + cw > target {
            break;
        }
        out.push(c);
        used += cw;
    }
    out.push('…');
    out
}

/// Detect terminal columns: explicit `COLUMNS` env -> TTY `TIOCGWINSZ` -> 200 when piped
/// (so commands and run IDs in non-TTY output are never truncated with ellipses).
pub(crate) fn detect_terminal_width() -> usize {
    if let Ok(raw) = std::env::var("COLUMNS") {
        if let Ok(n) = raw.trim().parse::<usize>() {
            if n >= 40 {
                return n;
            }
        }
    }
    #[cfg(unix)]
    unsafe {
        if libc::isatty(libc::STDOUT_FILENO) == 1 {
            let mut ws: libc::winsize = std::mem::zeroed();
            if libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) == 0 && ws.ws_col >= 40 {
                return ws.ws_col as usize;
            }
        }
    }
    200
}

#[allow(dead_code)]
pub(super) fn format_table_row(row: &TableRow) -> String {
    format_table_row_with_width(row, 100)
}

pub(super) fn format_table_row_with_width(row: &TableRow, term_w: usize) -> String {
    if term_w <= 100 {
        // Compact 100-char layout for narrow/piped terminals (keeps exact 6-column contract).
        let title = clip_chars(&row.title, 26);
        let focus = clip_chars(&row.focus, 22);
        let next = clip_chars(&row.next, 32);
        let line = format!(
            "[{}] [{}] {} · {} · {} · 下一步：{}",
            row.id, row.repo, title, row.state, focus, next
        );
        return if row.missing_class {
            let suffix = " · 缺类别";
            let max_body = 100usize.saturating_sub(suffix.chars().count());
            format!("{}{}", clip_chars(&line, max_body), suffix)
        } else {
            clip_chars(&line, 100)
        };
    }

    // Wide terminal layout: allocate budgets dynamically based on terminal width so titles,
    // focus badges, and next commands stay untruncated whenever space allows.
    let suffix = if row.missing_class { " · 缺类别" } else { "" };
    let fixed_prefix = format!("[{}] [{}] ", row.id, row.repo);
    let fixed_mid = format!(" · {} · ", row.state);
    let fixed_next = " · 下一步：";
    let overhead = str_display_width(&fixed_prefix)
        + str_display_width(&fixed_mid)
        + str_display_width(fixed_next)
        + str_display_width(suffix);
    let avail = term_w.saturating_sub(overhead);

    let tw = str_display_width(&row.title);
    let fw = str_display_width(&row.focus);
    let nw = str_display_width(&row.next);

    let (title_s, focus_s, next_s) = if tw + fw + nw <= avail {
        (row.title.clone(), row.focus.clone(), row.next.clone())
    } else {
        // Keep executable `next` command untruncated so controllers can copy-paste verbatim;
        // shrink `title` and `focus` within the remaining width.
        let rem = avail.saturating_sub(nw);
        let mut f_cap = fw.min((rem * 45 / 100).max(24));
        let mut t_cap = rem.saturating_sub(f_cap).max(16);
        if tw < t_cap {
            let spare = t_cap - tw;
            t_cap = tw;
            f_cap += spare.min(fw.saturating_sub(f_cap));
        }
        (
            clip_display_width(&row.title, t_cap),
            clip_display_width(&row.focus, f_cap),
            row.next.clone(),
        )
    };

    format!(
        "{fixed_prefix}{title_s}{fixed_mid}{focus_s}{fixed_next}{next_s}{suffix}"
    )
}

pub(crate) fn format_compact_table_row(
    id: &str,
    repo: &str,
    title: &str,
    state: &str,
    focus: &str,
    next: &str,
    term_w: usize,
) -> String {
    let row = TableRow {
        id: id.to_string(),
        repo: repo.to_string(),
        title: title.to_string(),
        state: state.to_string(),
        focus: focus.to_string(),
        next: next.to_string(),
        is_ephemeral: false,
        run_id: String::new(),
        missing_class: false,
        is_claimed: false,
        is_owner_pending: false,
    };
    format_table_row_with_width(&row, term_w)
}

#[allow(dead_code)]
fn render_layer0_summary(counts: &HashMap<&str, usize>) -> String {
    render_layer0_summary_with_eta(counts, None)
}

pub(super) fn render_layer0_summary_with_eta(
    counts: &HashMap<&str, usize>,
    dag_eta: Option<&crate::eta::DagEtaSummary>,
) -> String {
    render_layer0_summary_with_pulse(counts, None, dag_eta)
}

pub(super) fn render_layer0_summary_with_pulse(
    counts: &HashMap<&str, usize>,
    work_pulse: Option<&crate::pulse::WorkPulseCounts>,
    dag_eta: Option<&crate::eta::DagEtaSummary>,
) -> String {
    let (wait_part, deferred_cnt) = match work_pulse {
        Some(wp) if wp.timed > 0 => (
            format!("等待 {} · 定时 {}", wp.waiting_dep, wp.timed),
            wp.deferred,
        ),
        Some(wp) => (format!("等待 {}", wp.waiting_dep), wp.deferred),
        None => (
            format!("等待 {}", counts.get("blocked").copied().unwrap_or(0)),
            counts.get("deferred").copied().unwrap_or(0),
        ),
    };
    let mut line = format!(
        "工作表：需处理 {} · 就绪 {} · 待闭环 {} · 推进中 {} · {wait_part} · 暂缓 {deferred_cnt}",
        counts.get("attention").copied().unwrap_or(0),
        counts.get("ready").copied().unwrap_or(0),
        counts.get("verify").copied().unwrap_or(0),
        counts.get("active").copied().unwrap_or(0),
    );
    let owner_pending = counts.get("owner_pending").copied().unwrap_or(0);
    if owner_pending > 0 {
        line.push_str(&format!(" · 待拍板 {owner_pending}"));
    }
    let claimed_cnt = counts.get("claimed").copied().unwrap_or(0);
    if claimed_cnt > 0 {
        line.push_str(&format!(" · 处理中 {claimed_cnt}"));
    }
    if let Some(dag) = dag_eta {
        if dag.write_chains > 0 || !dag.owner_blocked.is_empty() || dag.external_wait_count > 0 {
            line.push_str(&format!(" · {}", dag.headline));
        }
    }
    line
}

pub(super) fn waiting_work_for_owner<'a>(owner_id: &str, all_items: &'a [WorkItem]) -> Vec<&'a WorkItem> {
    let mut waiters: Vec<&WorkItem> = all_items
        .iter()
        .filter(|w| {
            w.owner.is_none()
                && w.state != "done"
                && w.wait_on.iter().any(|c| {
                    c.strip_prefix("owner:").is_some_and(|raw| {
                        let trimmed = raw.trim();
                        normalize_work_id(trimmed).as_deref() == Some(owner_id)
                            || trimmed.eq_ignore_ascii_case(owner_id)
                    })
                })
        })
        .collect();
    waiters.sort_by(|a, b| a.id.cmp(&b.id));
    waiters
}

#[allow(dead_code)]
pub(super) fn render_card(item: &WorkItem, all_items: &[WorkItem], state: &Path, now_epoch: i64) -> String {
    render_card_with_eta(item, all_items, state, now_epoch, None)
}

pub(super) fn owner_drop_location_for(item: &WorkItem) -> Option<String> {
    let ow = item.owner.as_ref()?;
    if ow.kind != "act" {
        return None;
    }
    if !ow.drop_path.trim().is_empty() {
        return Some(ow.drop_path.trim().to_string());
    }
    if !item.repo.trim().is_empty() {
        return crate::config::load_repo_owner_drop_first_display(Path::new(&item.repo));
    }
    None
}

pub(super) fn render_card_with_eta(
    item: &WorkItem,
    all_items: &[WorkItem],
    state: &Path,
    now_epoch: i64,
    dag_eta: Option<&crate::eta::DagEtaSummary>,
) -> String {
    let mut lines = Vec::new();
    let age = format_age(&item.state_since, now_epoch);
    let age_str = if age.is_empty() {
        String::new()
    } else {
        format!("（已停留 {age}）")
    };
    let state_disp = if item.state == "verify" && item.applied && item.apply_conflicts.is_empty() {
        format!("{}（已合入待结项）", item.state)
    } else if item.state == "attention" && !item.apply_conflicts.is_empty() {
        format!("{}（合入中（有冲突））", item.state)
    } else {
        item.state.clone()
    };
    lines.push(format!(
        "[{}] {} · [{}] · 状态：{}{}",
        item.id,
        item.title,
        item.repo_label(),
        state_disp,
        age_str
    ));
    if item.owner.is_none() && item.state != "done" {
        if let Some(dag) = dag_eta {
            if let Some(ie) = dag.items.iter().find(|x| x.id == item.id) {
                let skip_empty_eta =
                    ie.short_text == "-" && ie.blocker.is_none() && ie.upstream_path.len() <= 1;
                if !skip_empty_eta {
                    let prefix = if ie.blocker.is_some() {
                        "预估（停表）"
                    } else {
                        "预估"
                    };
                    let own_note = if ie.upstream_path.len() <= 1
                        && ie.blocker.is_none()
                        && ie.dev_p50_sec > 0.0
                    {
                        format!(
                            "〔本项约 {}〕",
                            crate::eta::format_duration_range(ie.dev_p50_sec, ie.dev_p75_sec)
                        )
                    } else {
                        String::new()
                    };
                    lines.push(format!("{prefix}：{}{own_note}", ie.short_text));
                }
                if ie.upstream_path.len() > 1 {
                    lines.push(format!("上游关键路径：{}", ie.upstream_path.join(" → ")));
                    let by_id: HashMap<&str, &crate::eta::WorkItemEta> =
                        dag.items.iter().map(|x| (x.id.as_str(), x)).collect();
                    for uid in &ie.upstream_path {
                        if let Some(ue) = by_id.get(uid.as_str()) {
                            let own_part = if ue.dev_p50_sec > 0.0 {
                                format!(
                                    "（本项约 {}）",
                                    crate::eta::format_duration_range(
                                        ue.dev_p50_sec,
                                        ue.dev_p75_sec
                                    )
                                )
                            } else {
                                String::new()
                            };
                            lines.push(format!(
                                "  - [{}] {}：{}{own_part}",
                                ue.id,
                                clip_chars(&ue.title, 28),
                                ue.short_text
                            ));
                        } else if let Some(w) = all_items.iter().find(|w| &w.id == uid) {
                            lines.push(format!(
                                "  - [{}] {}（{}）",
                                w.id,
                                clip_chars(&w.title, 28),
                                w.state
                            ));
                        } else {
                            lines.push(format!("  - [{uid}]"));
                        }
                    }
                }
            }
        }
    }
    if let Some(ow) = &item.owner {
        lines.push(format!(
            "所有者事项：{}（{}）",
            OwnerInfo::kind_label(&ow.kind),
            ow.kind
        ));
        if !ow.ask.is_empty() {
            lines.push(format!("要你回答：{}", ow.ask));
        }
        if let Some(loc) = owner_drop_location_for(item) {
            lines.push(format!(
                "交付位置：本机材料可放 {loc}，主控会自动看到（跨机或网页操作请在对话说一声）"
            ));
        }
        if !ow.last_drop_hint.is_empty() && item.state != "done" {
            lines.push(format!("交接提示：{}", ow.last_drop_hint));
        }
        if !ow.recommendation.is_empty() {
            lines.push(format!("主控建议：{}", ow.recommendation));
        }
        if !ow.if_undecided.is_empty() {
            lines.push(format!("不定会怎样：{}", ow.if_undecided));
        }
        if !ow.cost.is_empty() {
            lines.push(format!("成本：{}", ow.cost));
        }
        if item.is_missing_owner_fields() && item.state != "done" {
            lines.push(owner_backfill_hint(&item.id));
        }
        let waiters = waiting_work_for_owner(&item.id, all_items);
        if !waiters.is_empty() {
            lines.push("在等它的工作：".to_string());
            for w in waiters {
                let mut parts = vec![format!("[{}] {}", w.id, w.title)];
                if !w.done_when.trim().is_empty() {
                    parts.push(format!("完成条件：{}", w.done_when.trim()));
                }
                if !w.brief.trim().is_empty() {
                    parts.push(format!("说明：{}", w.brief.trim()));
                }
                lines.push(format!("  - {}", parts.join(" · ")));
            }
        }
        if item.state != "done" {
            lines.push(format!("闭环：{}", owner_close_drop_hint(&item.id)));
        }
    }
    if !item.class.is_empty() {
        lines.push(format!("价值类别：{}", item.class));
    } else if item.is_missing_class() {
        lines.push("价值类别：缺类别（不参与补位，用 delegate work wait <ID> --class feat|unblock|infra|docs 补齐）".to_string());
    }
    if !item.files.is_empty() {
        lines.push(format!("改动路径：{}", item.files.join("、")));
    }
    if !item.done_when.is_empty() {
        lines.push(format!("完成条件：{}", item.done_when));
    }
    if item.needs_verify {
        lines.push("闭环要求：合入后需人工验证（--needs-verify）".to_string());
    }
    if !item.brief.is_empty() {
        let label = if item.owner.is_some() { "卡片" } else { "任务说明" };
        lines.push(format!("{label}：{}", item.brief));
    }
    if !item.owner_ref.is_empty() {
        let owner_path = if item.repo.is_empty() {
            "docs/owner/README.md".to_string()
        } else {
            format!("{}/docs/owner/README.md", item.repo)
        };
        lines.push(format!("所有者案头：{}（{}）", item.owner_ref, owner_path));
    }
    if !item.wait_on.is_empty() {
        lines.push("前置条件：".to_string());
        for cond in &item.wait_on {
            let ev = evaluate_condition(cond, item, all_items, state, now_epoch);
            let mark = if ev.satisfied { "✓" } else { "⏳" };
            let ptr = if ev.pointer.is_empty() {
                String::new()
            } else {
                format!("（{}）", ev.pointer)
            };
            lines.push(format!("  {mark} {} — {}{}", ev.raw, ev.detail, ptr));
        }
    }
    if !item.verify_on.is_empty() {
        lines.push("闭环条件：".to_string());
        for cond in &item.verify_on {
            let ev = evaluate_condition(cond, item, all_items, state, now_epoch);
            let mark = if ev.satisfied { "✓" } else { "⏳" };
            let ptr = if ev.pointer.is_empty() {
                String::new()
            } else {
                format!("（{}）", ev.pointer)
            };
            lines.push(format!("  {mark} {} — {}{}", ev.raw, ev.detail, ptr));
        }
    }
    if let Some(ad) = &item.auto_dispatch {
        let status = if ad.dispatched_run.is_empty() {
            "待触发".to_string()
        } else {
            format!("已派 {}", ad.dispatched_run)
        };
        let target_repo = resolve_auto_dispatch_repo(item, all_items, state);
        let repo_part = if !target_repo.is_empty() {
            format!(" · repo={}", short_repo_name(&target_repo))
        } else {
            String::new()
        };
        lines.push(format!(
            "自动派发：{status}{repo_part} · prompt={}{}",
            ad.prompt_file,
            if ad.start_args.is_empty() {
                String::new()
            } else {
                format!(" · args={}", ad.start_args.join(" "))
            }
        ));
    }
    if !item.runs.is_empty() {
        lines.push(format!("关联运行（{}）：", item.runs.len()));
        for rid in item.runs.iter().rev().take(5).rev() {
            if let Some(rdir) = find_live_run_dir(rid, &item.run_dirs, state) {
                let st = runs::state(&rdir);
                let meta = json(rdir.join("meta.json"));
                let sum = json(rdir.join("summary.json"));
                let applied_tag = if is_meta_replied(&meta) || is_applied_marker_superseded(&rdir) {
                    " · 已续作"
                } else if !run_conflict_markers_from_summary(&sum).is_empty() {
                    " · 合入中（有冲突）"
                } else if rdir.join(".applied").exists() || rdir.join(".applied-cleaned").exists() {
                    " · 已合入"
                } else if is_zero_change_delivered(&rdir, &meta, &sum) {
                    " · 已收取"
                } else {
                    ""
                };
                lines.push(format!("  - {rid} · {st}{applied_tag}（delegate show {rid}）"));
            } else if let Some(h) = folded_history_for_run(rid, state, Some(&item.repo)) {
                let is_replied = !h.replied_at.is_empty() || !h.children.is_empty();
                let suffix = if is_replied {
                    " · 已续作".to_string()
                } else if !h.applied_head.is_empty() {
                    format!(" · sha {}", &h.applied_head[..h.applied_head.len().min(7)])
                } else {
                    String::new()
                };
                lines.push(format!(
                    "  - {rid} · {}{suffix}（已清理 · delegate show {rid}）",
                    h.state
                ));
            } else {
                lines.push(format!("  - {rid}（delegate show {rid}）"));
            }
        }
    }
    if !item.artifacts.is_empty() {
        lines.push("待接线产物：".to_string());
        for art in &item.artifacts {
            let src = if art.source_run.is_empty() {
                String::new()
            } else {
                format!("（来源：{}）", art.source_run)
            };
            let note = if art.note.is_empty() {
                String::new()
            } else {
                format!(" — {}", art.note)
            };
            lines.push(format!("  - {}{}{}", art.path, note, src));
        }
    }
    if !item.followups.is_empty() {
        lines.push(format!(
            "细分待办（未完成 {} / 共 {}）：",
            item.pending_followups(),
            item.followups.len()
        ));
        for (i, f) in item.followups.iter().enumerate() {
            let mark = if f.done { "x" } else { " " };
            let anc = if f.anchor.is_empty() {
                String::new()
            } else {
                format!(" — {}", f.anchor)
            };
            lines.push(format!("  {}. [{}] [{}] {}{}", i + 1, mark, f.kind, f.text, anc));
        }
    }
    if let Some((note, at, until)) = item.active_claim(now_epoch) {
        let label = active_claim_label(note, at, now_epoch);
        let until_tag = if until.is_empty() {
            String::new()
        } else {
            format!("，提醒至 {until}")
        };
        lines.push(format!("{label}{until_tag}（释放：delegate work unclaim {}）", item.id));
    }
    if !item.run_claims.is_empty() {
        for (rid, rc) in &item.run_claims {
            if rc.is_active(now_epoch) {
                let label = active_claim_label(&rc.note, &rc.at, now_epoch);
                lines.push(format!(
                    "单 run 处理中：{} · {label}（提醒至 {}）",
                    rid,
                    if rc.until.is_empty() {
                        "无期限"
                    } else {
                        rc.until.as_str()
                    }
                ));
            }
        }
    }
    if item.state == "deferred" || !item.defer_reason.is_empty() {
        let streak_tag = if item.defer_streak >= 3 {
            format!(" · 反复暂缓（连续 {} 次）", item.defer_streak)
        } else {
            String::new()
        };
        lines.push(format!(
            "暂缓：{}（至 {}）{}",
            item.defer_reason,
            if item.defer_until.is_empty() {
                "已到期"
            } else {
                item.defer_until.as_str()
            },
            streak_tag
        ));
    }
    if !item.run_defers.is_empty() {
        for (rid, rd) in &item.run_defers {
            lines.push(format!(
                "单 run 暂缓：{} · {}（至 {}）",
                rid,
                rd.reason,
                if rd.until.is_empty() {
                    "已到期"
                } else {
                    rd.until.as_str()
                }
            ));
        }
    }
    if !item.apply_conflicts.is_empty() {
        lines.push(format!(
            "合入冲突文件（{}）：{}",
            item.apply_conflicts.len(),
            item.apply_conflicts.join("、")
        ));
        let next_hint = next_action_for(item, all_items, state);
        lines.push(format!("下一步：{next_hint}"));
    }
    if !item.reopen_reason.is_empty() {
        let at_tag = if item.reopened_at.is_empty() {
            String::new()
        } else {
            format!("（{}）", item.reopened_at)
        };
        lines.push(format!("重开原因：{}{at_tag}", item.reopen_reason));
    }
    if item.state == "done" {
        if item.closed_kind == "dropped" {
            lines.push(format!("放弃理由：{}", item.close_reason));
        } else {
            lines.push(format!("关闭证据：{}", item.close_evidence));
        }
    }

    // Layer-3 original pointers written deterministically by Host
    let mut ptrs = Vec::new();
    if let Some(rid) = item.latest_run_id() {
        ptrs.push(format!("delegate result {rid}"));
        ptrs.push(format!("delegate diff {rid} --total"));
    }
    if !item.brief.is_empty() {
        ptrs.push(item.brief.clone());
    }
    if !item.owner_ref.is_empty() {
        ptrs.push("docs/owner/README.md".into());
    }
    if !ptrs.is_empty() {
        lines.push(format!("原文：{}", ptrs.join(" · ")));
    }
    lines.join("\n")
}

