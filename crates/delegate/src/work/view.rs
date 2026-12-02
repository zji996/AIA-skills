use super::*;

/// Unified work-table computation shared by both `delegate work` (CLI) and
/// `delegate snapshot --json` (TUI) so counts, ephemeral unattached runs (`R:`),
/// and DAG ETA numbers come from a single source of truth.
pub(crate) struct UnifiedWorkView {
    pub(crate) items: Vec<WorkItem>,
    pub(crate) all_rows: Vec<TableRow>,
    pub(crate) counts: HashMap<&'static str, usize>,
    pub(crate) work_pulse: crate::pulse::WorkPulseCounts,
    pub(crate) dag_eta: Option<crate::eta::DagEtaSummary>,
    pub(crate) ephemeral_etas: HashMap<String, crate::eta::RunEta>,
    pub(crate) snapshot_items_json: Vec<Value>,
}

pub(crate) fn build_unified_work_view(
    items: Vec<WorkItem>,
    state: &Path,
    now_epoch: i64,
    repo_filter: Option<&str>,
    eta_model: &crate::speed::EtaModel,
    eta_ctx: &crate::eta::LiveContext,
    build_snapshot_json: bool,
) -> UnifiedWorkView {
    let (mut ephemeral, ephemeral_infos) = ephemeral_run_rows_with_info(&items, state, now_epoch);

    let dag_eta = if !items.is_empty() {
        Some(crate::eta::estimate_work_dag_in(
            &items,
            repo_filter,
            eta_model,
            eta_ctx,
        ))
    } else {
        None
    };

    let mut ephemeral_etas: HashMap<String, crate::eta::RunEta> = HashMap::new();
    let mut ephemeral_base_focus: HashMap<String, String> = HashMap::new();
    for row in &mut ephemeral {
        ephemeral_base_focus.insert(row.run_id.clone(), row.focus.clone());
        if let Some(info) = ephemeral_infos.get(&row.run_id) {
            let re = crate::eta::estimate_run_in(&info.run_dir, eta_model, eta_ctx);
            if re.stage != crate::eta::Stage::Done {
                row.focus = embed_focus_eta(&row.focus, &row.state, &re.compact_badge);
                ephemeral_etas.insert(row.run_id.clone(), re);
            }
        }
    }

    let item_eta_by_id: HashMap<&str, &crate::eta::WorkItemEta> = dag_eta
        .as_ref()
        .map(|d| d.items.iter().map(|ie| (ie.id.as_str(), ie)).collect())
        .unwrap_or_default();

    let mut snapshot_items_json: Vec<Value> = if build_snapshot_json {
        Vec::with_capacity(items.len() + ephemeral.len())
    } else {
        Vec::new()
    };

    let mut cond_cache: HashMap<(String, String), CondEval> = HashMap::new();
    let mut all_rows: Vec<TableRow> = items
        .iter()
        .map(|w| {
            let active_claim_opt = w.active_claim_for_latest_or_item(now_epoch);
            let is_claimed = active_claim_opt.is_some();
            let base_focus = focus_for_item(w, &items, state, now_epoch);
            let next_act = if is_claimed {
                format!("work unclaim {}", w.id)
            } else {
                next_action_for(w, &items, state)
            };
            let repo_lbl = w.repo_label();
            let focus = if is_claimed {
                base_focus.clone()
            } else if w.owner.is_none() {
                if let Some(ie) = item_eta_by_id.get(w.id.as_str()) {
                    embed_focus_eta(&base_focus, &w.state, &ie.focus_badge)
                } else {
                    base_focus.clone()
                }
            } else {
                base_focus.clone()
            };
            if build_snapshot_json {
                let mut obj = w.to_json();
                obj["repoLabel"] = json!(repo_lbl);
                obj["focus"] = json!(base_focus);
                obj["next"] = json!(next_act);
                if let Some((note, at, until)) = active_claim_opt {
                    obj["claimed"] = json!(true);
                    obj["claimLabel"] = json!(active_claim_label(note, at, now_epoch));
                    if !until.is_empty() {
                        obj["claimUntil"] = json!(until);
                    }
                    if !note.is_empty() {
                        obj["claimNote"] = json!(note);
                    }
                    if !at.is_empty() {
                        obj["claimAt"] = json!(at);
                    }
                }
                let is_closed = w.state == "done" || w.closed_kind == "dropped";
                if !is_closed && !w.wait_on.is_empty() {
                    obj["waitOnStatus"] = json!(w
                        .wait_on
                        .iter()
                        .map(|c| {
                            let ev = cond_cache
                                .entry((w.repo.clone(), c.clone()))
                                .or_insert_with(|| {
                                    evaluate_condition(c, w, &items, state, now_epoch)
                                });
                            json!({
                                "condition": ev.raw,
                                "satisfied": ev.satisfied,
                                "detail": ev.detail,
                                "pointer": ev.pointer,
                            })
                        })
                        .collect::<Vec<_>>());
                }
                if !is_closed && !w.verify_on.is_empty() {
                    obj["verifyOnStatus"] = json!(w
                        .verify_on
                        .iter()
                        .map(|c| {
                            let ev = cond_cache
                                .entry((w.repo.clone(), c.clone()))
                                .or_insert_with(|| {
                                    evaluate_condition(c, w, &items, state, now_epoch)
                                });
                            json!({
                                "condition": ev.raw,
                                "satisfied": ev.satisfied,
                                "detail": ev.detail,
                                "pointer": ev.pointer,
                            })
                        })
                        .collect::<Vec<_>>());
                }
                if let Some(ie) = item_eta_by_id.get(w.id.as_str()) {
                    obj["eta"] = ie.to_json();
                }
                snapshot_items_json.push(obj);
            }
            TableRow {
                id: w.id.clone(),
                repo: repo_lbl,
                title: w.title.clone(),
                state: w.state.clone(),
                focus,
                next: next_act,
                is_ephemeral: false,
                run_id: w.latest_run_id().unwrap_or("").to_string(),
                missing_class: w.is_missing_class(),
                is_claimed,
                is_owner_pending: is_owner_pending_item(w),
            }
        })
        .collect();

    if build_snapshot_json {
        for r in &ephemeral {
            let info = ephemeral_infos.get(&r.run_id);
            let base_f = ephemeral_base_focus
                .get(&r.run_id)
                .map(String::as_str)
                .unwrap_or(&r.focus);
            let mut obj = json!({
                "id": r.id,
                "ephemeral": true,
                "title": r.title,
                "repo": info.map(|i| i.repo_path.as_str()).unwrap_or(""),
                "repoLabel": r.repo,
                "state": r.state,
                "focus": base_f,
                "next": r.next,
                "runs": [r.run_id],
                "run": r.run_id,
                "createdAt": info.map(|i| i.started_at.as_str()).unwrap_or(""),
                "updatedAt": info.map(|i| i.updated_at.as_str()).unwrap_or(""),
                "stateSince": info.map(|i| i.started_at.as_str()).unwrap_or(""),
            });
            if let Some(re) = ephemeral_etas.get(&r.run_id) {
                obj["eta"] = re.to_json();
            }
            snapshot_items_json.push(obj);
        }
    }

    all_rows.extend(ephemeral);

    if let Some(rf) = repo_filter {
        let rf_low = rf.to_ascii_lowercase();
        all_rows.retain(|r| r.repo.to_ascii_lowercase().contains(&rf_low));
    }

    let mut counts: HashMap<&'static str, usize> = HashMap::new();
    for r in &all_rows {
        if r.is_owner_pending {
            *counts.entry("owner_pending").or_insert(0) += 1;
            continue;
        }
        if r.is_claimed && r.state != "done" {
            *counts.entry("claimed").or_insert(0) += 1;
            continue;
        }
        for &st in &STATES {
            if r.state == st {
                *counts.entry(st).or_insert(0) += 1;
            }
        }
    }

    let work_pulse = if build_snapshot_json && repo_filter.is_none() {
        crate::pulse::count_work_pulse(&snapshot_items_json)
    } else {
        let item_by_id: HashMap<&str, &WorkItem> =
            items.iter().map(|w| (w.id.as_str(), w)).collect();
        let pulse_items: Vec<Value> = all_rows
            .iter()
            .filter_map(|r| {
                if r.is_ephemeral {
                    Some(json!({ "id": r.id, "ephemeral": true, "state": r.state }))
                } else {
                    item_by_id.get(r.id.as_str()).map(|w| w.to_json())
                }
            })
            .collect();
        crate::pulse::count_work_pulse(&pulse_items)
    };

    UnifiedWorkView {
        items,
        all_rows,
        counts,
        work_pulse,
        dag_eta,
        ephemeral_etas,
        snapshot_items_json,
    }
}

pub(crate) fn visible_runs_for_work(items: &[WorkItem], state: &Path, now_epoch: i64) -> Vec<PathBuf> {
    let (_, ephemeral_infos) = ephemeral_run_rows_with_info(items, state, now_epoch);
    let mut visible_runs: Vec<PathBuf> = ephemeral_infos
        .values()
        .map(|i| i.run_dir.clone())
        .collect();
    for w in items {
        if w.state != "done" {
            for p in w.run_dirs.values() {
                let pb = PathBuf::from(p);
                if !visible_runs.contains(&pb) {
                    visible_runs.push(pb);
                }
            }
        }
    }
    visible_runs
}

pub(super) fn render_owner_list(
    items: &[WorkItem],
    state: &Path,
    now_epoch: i64,
    show_all: bool,
    state_filter: Option<&str>,
    repo_filter: Option<&str>,
    json_mode: bool,
) -> Res<i32> {
    let mut owner_items: Vec<&WorkItem> = items
        .iter()
        .filter(|w| w.owner.is_some())
        .filter(|w| {
            if let Some(rf) = repo_filter {
                w.repo_label()
                    .to_ascii_lowercase()
                    .contains(&rf.to_ascii_lowercase())
            } else {
                true
            }
        })
        .filter(|w| {
            if let Some(sf) = state_filter {
                w.state == sf
            } else {
                true
            }
        })
        .collect();

    let mut open: Vec<&WorkItem> = Vec::new();
    let mut deferred: Vec<&WorkItem> = Vec::new();
    let mut dropped: Vec<&WorkItem> = Vec::new();
    let mut closed: Vec<&WorkItem> = Vec::new();
    for w in owner_items.drain(..) {
        if w.state == "done" {
            if w.closed_kind == "dropped" {
                dropped.push(w);
            } else {
                closed.push(w);
            }
        } else if w.state == "deferred" {
            deferred.push(w);
        } else {
            open.push(w);
        }
    }

    let mut blocking_by_id: HashMap<&str, Vec<String>> = HashMap::new();
    let mut wait_secs_by_id: HashMap<&str, i64> = HashMap::new();
    for w in open.iter().chain(deferred.iter()).chain(dropped.iter()).chain(closed.iter()) {
        blocking_by_id.insert(w.id.as_str(), owner_blocking_ids(&w.id, items));
        wait_secs_by_id.insert(w.id.as_str(), owner_waiting_secs(w, now_epoch));
    }

    open.sort_by(|a, b| {
        let ka = a
            .owner
            .as_ref()
            .map(|o| OwnerInfo::kind_priority(&o.kind))
            .unwrap_or(9);
        let kb = b
            .owner
            .as_ref()
            .map(|o| OwnerInfo::kind_priority(&o.kind))
            .unwrap_or(9);
        let ba = !blocking_by_id.get(a.id.as_str()).is_none_or(Vec::is_empty);
        let bb = !blocking_by_id.get(b.id.as_str()).is_none_or(Vec::is_empty);
        let wa = wait_secs_by_id.get(a.id.as_str()).copied().unwrap_or(0);
        let wb = wait_secs_by_id.get(b.id.as_str()).copied().unwrap_or(0);
        ka.cmp(&kb)
            .then_with(|| bb.cmp(&ba))
            .then_with(|| wb.cmp(&wa))
            .then_with(|| a.id.cmp(&b.id))
    });
    deferred.sort_by(|a, b| {
        let ka = a
            .owner
            .as_ref()
            .map(|o| OwnerInfo::kind_priority(&o.kind))
            .unwrap_or(9);
        let kb = b
            .owner
            .as_ref()
            .map(|o| OwnerInfo::kind_priority(&o.kind))
            .unwrap_or(9);
        ka.cmp(&kb)
            .then_with(|| a.defer_until.cmp(&b.defer_until))
            .then_with(|| a.id.cmp(&b.id))
    });
    dropped.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then_with(|| a.id.cmp(&b.id)));
    closed.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then_with(|| a.id.cmp(&b.id)));

    let count_kind = |k: &str| -> usize {
        open.iter()
            .filter(|w| w.owner.as_ref().is_some_and(|o| o.kind == k))
            .count()
    };
    let n_act = count_kind("act");
    let n_nod = count_kind("nod");
    let n_card = count_kind("card");
    let n_dir = count_kind("direction");
    let expand_deferred = show_all || state_filter == Some("deferred");

    if json_mode {
        let emit_owner_json = |w: &WorkItem| {
            let mut obj = w.to_json();
            let ws = wait_secs_by_id.get(w.id.as_str()).copied().unwrap_or(0);
            let bl = blocking_by_id.get(w.id.as_str()).cloned().unwrap_or_default();
            obj["repoLabel"] = json!(w.repo_label());
            obj["focus"] = json!(focus_for_item(w, items, state, now_epoch));
            obj["next"] = json!(next_action_for(w, items, state));
            obj["waitingSecs"] = json!(ws);
            obj["waitingAge"] = json!(crate::eta::format_age_short(ws));
            obj["blocking"] = json!(bl);
            println!("{obj}");
        };
        for w in &open {
            emit_owner_json(w);
        }
        if expand_deferred {
            for w in &deferred {
                emit_owner_json(w);
            }
        }
        for w in &dropped {
            emit_owner_json(w);
        }
        if show_all || state_filter == Some("done") {
            for w in &closed {
                emit_owner_json(w);
            }
        }
        let drop_snap = crate::owner_drop::inspect_readonly(state, items, None);
        let filtered_drops: Vec<Value> = drop_snap
            .pending
            .iter()
            .filter(|d| match repo_filter {
                Some(rf) => d.repo_label == rf || d.repo == rf,
                None => true,
            })
            .map(|d| d.to_json())
            .collect();
        let mut summary = json!({
            "open": open.len(),
            "act": n_act,
            "nod": n_nod,
            "card": n_card,
            "direction": n_dir,
            "deferred": deferred.len(),
            "dropped": dropped.len(),
            "closed": closed.len(),
        });
        if !filtered_drops.is_empty() {
            summary["ownerDrops"] = json!(filtered_drops);
        }
        println!("{}", json!({ "ownerSummary": summary }));
        return Ok(0);
    }

    let deferred_part = if deferred.is_empty() {
        String::new()
    } else {
        format!(" · 暂缓 {}", deferred.len())
    };
    let dropped_part = if dropped.is_empty() {
        String::new()
    } else {
        format!(" · 已否 {}", dropped.len())
    };
    println!(
        "等你 {}（动手 {n_act} · 点头 {n_nod} · 看卡 {n_card} · 方向 {n_dir}）{deferred_part}{dropped_part}",
        open.len()
    );

    if open.is_empty() {
        println!("（当前无待所有者处理项）");
    } else {
        for &kind in &OWNER_KINDS {
            let group: Vec<&&WorkItem> = open
                .iter()
                .filter(|w| w.owner.as_ref().is_some_and(|o| o.kind == kind))
                .collect();
            if group.is_empty() {
                continue;
            }
            println!("\n## {} ({})", OwnerInfo::kind_label(kind), group.len());
            for w in group {
                let ow = w.owner.as_ref().unwrap();
                let ask = if ow.ask.is_empty() {
                    w.title.as_str()
                } else {
                    ow.ask.as_str()
                };
                let ws = wait_secs_by_id.get(w.id.as_str()).copied().unwrap_or(0);
                let age_tag = format!(" · 已等 {}", crate::eta::format_age_short(ws));
                let missing_tag = if w.is_missing_owner_fields() {
                    " · 缺建议"
                } else {
                    ""
                };
                println!("[{}] [{}] {}{}{}", w.id, w.repo_label(), ask, age_tag, missing_tag);
                if let Some(bl) = blocking_by_id.get(w.id.as_str()) {
                    if !bl.is_empty() {
                        println!("  阻塞：{}", bl.join("、"));
                    }
                }
                if let Some(loc) = owner_drop_location_for(w) {
                    println!(
                        "  交付位置：本机材料可放 {loc}，主控会自动看到（跨机或网页操作请在对话说一声）"
                    );
                }
                if !ow.last_drop_hint.is_empty() {
                    println!("  交接提示：{}", ow.last_drop_hint);
                }
                if !ow.recommendation.is_empty() {
                    println!("  建议：{}", ow.recommendation);
                }
                if !ow.if_undecided.is_empty() {
                    println!("  不定：{}", ow.if_undecided);
                }
                if !ow.cost.is_empty() {
                    println!("  成本：{}", ow.cost);
                }
                if !w.brief.is_empty() {
                    println!("  卡片：{}", w.brief);
                }
                if w.is_missing_owner_fields() {
                    println!("  {}", owner_backfill_hint(&w.id));
                }
                println!("  下一步：{}", owner_close_drop_hint(&w.id));
            }
        }
    }

    if !deferred.is_empty() {
        if expand_deferred {
            println!("\n## 暂缓 ({})", deferred.len());
            for w in &deferred {
                let ow = w.owner.as_ref().unwrap();
                let ask = if ow.ask.is_empty() {
                    w.title.as_str()
                } else {
                    ow.ask.as_str()
                };
                let until_str = if w.defer_until.is_empty() {
                    "已到期"
                } else {
                    w.defer_until.as_str()
                };
                let reason_str = if w.defer_reason.is_empty() {
                    String::new()
                } else {
                    format!("：{}", w.defer_reason)
                };
                println!(
                    "[{}] [{}] [{}] {} · 暂缓（至 {}{}）",
                    w.id,
                    OwnerInfo::kind_label(&ow.kind),
                    w.repo_label(),
                    ask,
                    until_str,
                    reason_str
                );
                if let Some(bl) = blocking_by_id.get(w.id.as_str()) {
                    if !bl.is_empty() {
                        println!("  阻塞：{}", bl.join("、"));
                    }
                }
                println!("  下一步：{}", owner_close_drop_hint(&w.id));
            }
        } else {
            println!("（另有 {} 项已暂缓：delegate work --owner --all）", deferred.len());
        }
    }

    let drop_snap = crate::owner_drop::inspect_readonly(state, items, None);
    let filtered_drops: Vec<&crate::owner_drop::PendingDrop> = drop_snap
        .pending
        .iter()
        .filter(|d| match repo_filter {
            Some(rf) => d.repo_label == rf || d.repo == rf,
            None => true,
        })
        .collect();
    if !filtered_drops.is_empty() {
        println!("\n## 交接目录新投递 ({})", filtered_drops.len());
        for d in &filtered_drops {
            let sz = crate::owner_drop::format_size_human(d.size);
            let t = d.local_time_short();
            let match_note = if !d.matched_ids.is_empty() {
                format!("，可能对应 {}", d.matched_ids.join("、"))
            } else if let Some(ref sid) = d.sole_open_act_id {
                format!("（本仓待动手项：{sid}）")
            } else {
                String::new()
            };
            println!("[{}] {}（{}，{}）{}", d.repo_label, d.rel_path, sz, t, match_note);
        }
    }

    if !dropped.is_empty() {
        println!("\n## 已否 ({})", dropped.len());
        for w in &dropped {
            let ow = w.owner.as_ref().unwrap();
            let ask = if ow.ask.is_empty() {
                w.title.as_str()
            } else {
                ow.ask.as_str()
            };
            let date = if w.updated_at.len() >= 10 {
                &w.updated_at[..10]
            } else {
                ""
            };
            let date_tag = if date.is_empty() {
                String::new()
            } else {
                format!("（{date}）")
            };
            println!(
                "[{}] [{}] {} — {}{}",
                w.id,
                w.repo_label(),
                ask,
                w.close_reason,
                date_tag
            );
        }
    }

    if (show_all || state_filter == Some("done")) && !closed.is_empty() {
        println!("\n## 已定 ({})", closed.len());
        for w in &closed {
            let ow = w.owner.as_ref().unwrap();
            let ask = if ow.ask.is_empty() {
                w.title.as_str()
            } else {
                ow.ask.as_str()
            };
            println!("[{}] [{}] {} — {}", w.id, w.repo_label(), ask, w.close_evidence);
        }
    }

    println!("\n卡片：delegate work show <ID> · 关闭：delegate work close <ID> --evidence \"所有者：…\" · 否决：delegate work drop <ID> --reason \"…\"");
    Ok(0)
}

