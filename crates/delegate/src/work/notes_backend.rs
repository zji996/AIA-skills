use super::*;

// ---------------------------------------------------------------------------
// Thin-shell backend for `delegate note` (reads/writes work.jsonl, zero notes.json writes)
// ---------------------------------------------------------------------------

fn work_item_to_chain_notes(w: &WorkItem, all_runs_in_repo: &[PathBuf]) -> Option<notes::ChainNotes> {
    if w.followups.is_empty() {
        return None;
    }
    let root = if !w.note_root.is_empty() {
        w.note_root.clone()
    } else {
        w.runs.first().cloned().unwrap_or_else(|| w.id.clone())
    };
    let latest_run = w
        .runs
        .last()
        .cloned()
        .unwrap_or_else(|| root.clone());
    let live_ids: HashSet<String> = all_runs_in_repo
        .iter()
        .map(|p| notes::run_id(p, &json(p.join("meta.json"))))
        .collect();
    let has_live = w.runs.iter().any(|r| live_ids.contains(r));
    let items: Vec<notes::NoteItem> = w
        .followups
        .iter()
        .map(|f| notes::NoteItem {
            text: f.text.clone(),
            created_at: f.created_at.clone(),
            done: f.done,
            done_at: f.done_at.clone(),
        })
        .collect();
    Some(notes::ChainNotes {
        root,
        runs: w.runs.clone(),
        name: if w.title.is_empty() {
            latest_run.clone()
        } else {
            w.title.clone()
        },
        latest_run,
        cleaned: w.cleaned || !has_live,
        applied: w.applied,
        items,
    })
}

fn item_belongs_to_runs_root(w: &WorkItem, root: &Path) -> bool {
    let root_canon = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    for p in w.run_dirs.values() {
        if let Some(parent) = Path::new(p).parent() {
            let pc = fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
            if pc == root_canon {
                return true;
            }
        }
    }
    // Check if root is `<w.repo>/.local/run/delegate`
    if !w.repo.is_empty() {
        let candidate = Path::new(&w.repo).join(".local/run/delegate");
        let cc = fs::canonicalize(&candidate).unwrap_or(candidate);
        if cc == root_canon {
            return true;
        }
        // Only match current_repo_str() when `root` IS the current process's runs_root()
        // (supports custom DELEGATE_RUNS overrides without leaking across repos in snapshot).
        let cur_root = runs_root();
        let cur_root_canon = fs::canonicalize(&cur_root).unwrap_or(cur_root);
        let cur_repo = current_repo_str();
        if root_canon == cur_root_canon && !cur_repo.is_empty() && w.repo == cur_repo {
            return true;
        }
    }
    // Fallback: if run dirs are empty and repo is empty
    w.run_dirs.is_empty() && w.repo.is_empty()
}

fn load_items_for_notes(state: &Path) -> Vec<WorkItem> {
    let mut items = load_raw(state);
    if items.is_empty() && needs_legacy_migration(state) {
        let _ = migrate_legacy_impl(state, &mut items, false);
    }
    items
}

pub fn note_chains_for_current_root(all: &[PathBuf]) -> Vec<notes::ChainNotes> {
    note_chains_for_root(&runs_root(), all)
}

pub fn note_chains_for_root_with_items(
    root: &Path,
    all: &[PathBuf],
    items: &[WorkItem],
) -> Vec<notes::ChainNotes> {
    items
        .iter()
        .filter(|w| !w.followups.is_empty() && item_belongs_to_runs_root(w, root))
        .filter_map(|w| work_item_to_chain_notes(w, all))
        .collect()
}

pub fn note_chains_for_root(root: &Path, all: &[PathBuf]) -> Vec<notes::ChainNotes> {
    let items = load_items_for_notes(&state_dir());
    note_chains_for_root_with_items(root, all, &items)
}

pub fn note_chain_for_run_with_items(
    run: &Path,
    all: &[PathBuf],
    items: &[WorkItem],
) -> Option<notes::ChainNotes> {
    let (_, _, members, _) = notes::chain_info_for(run, all);
    items
        .iter()
        .find(|w| !w.followups.is_empty() && members.iter().any(|m| w.matches_run(m)))
        .and_then(|w| work_item_to_chain_notes(w, all))
}

pub fn note_chain_for_run(run: &Path, all: &[PathBuf]) -> Option<notes::ChainNotes> {
    let items = load_items_for_notes(&state_dir());
    note_chain_for_run_with_items(run, all, &items)
}

pub fn note_add_for_run(
    run_opt: Option<&Path>,
    cleaned_run_id: Option<&str>,
    text: &str,
    all: &[PathBuf],
) -> Res<(notes::ChainNotes, usize)> {
    let state = state_dir();
    fs::create_dir_all(&state).map_err(|e| e.to_string())?;
    let _guard = crate::locks::acquire_state(&state).map_err(|e| e.to_string())?;
    let mut items = load_raw(&state);
    let _ = migrate_legacy_locked(&state, &mut items);
    let now_iso = iso();

    let (pos, latest_id) = if let Some(run) = run_opt {
        let (root_id, chain_name, members, latest_run) = notes::chain_info_for(run, all);
        let meta = json(run.join("meta.json"));
        let wid = s(&meta, "workId");
        let repo = events::repo_for_meta(&meta);
        let applied = members.iter().any(|id| {
            all.iter().any(|p| {
                notes::run_id(p, &json(p.join("meta.json"))) == *id
                    && (p.join(".applied").exists() || p.join(".applied-cleaned").exists())
            })
        }) || run.join(".applied").exists()
            || run.join(".applied-cleaned").exists();

        let existing = items.iter().position(|w| {
            (!wid.is_empty() && w.id == wid)
                || (!w.note_root.is_empty() && w.note_root == root_id)
                || members.iter().any(|m| w.matches_run(m))
        });
        let idx = if let Some(p) = existing {
            p
        } else {
            let id = next_id_locked(&state, &items);
            let w = WorkItem {
                id,
                title: chain_name.clone(),
                repo: repo.clone(),
                state: if applied {
                    "verify".into()
                } else {
                    "attention".into()
                },
                created_at: now_iso.clone(),
                updated_at: now_iso.clone(),
                state_since: now_iso.clone(),
                origin: "note".into(),
                note_root: root_id.clone(),
                applied,
                cleaned: false,
                ..Default::default()
            };
            items.push(w);
            items.len() - 1
        };
        let entry = &mut items[idx];
        if entry.note_root.is_empty() {
            entry.note_root = root_id;
        }
        if entry.title.is_empty() {
            entry.title = chain_name;
        }
        entry.applied |= applied;
        entry.cleaned = false;
        for m in &members {
            let rdir = all
                .iter()
                .find(|p| notes::run_id(p, &json(p.join("meta.json"))) == *m)
                .map(PathBuf::as_path)
                .or_else(|| (notes::run_id(run, &meta) == *m).then_some(run));
            entry.add_run(m, rdir, Some(&repo));
        }
        (idx, latest_run)
    } else if let Some(cid) = cleaned_run_id {
        let idx = items
            .iter()
            .position(|w| w.matches_run(cid))
            .ok_or_else(|| format!("run '{cid}' not found"))?;
        (idx, cid.to_string())
    } else {
        return Err("missing target run".into());
    };

    let entry = &mut items[pos];
    let next_fid = entry.followups.iter().map(|f| f.id).max().unwrap_or(0) + 1;
    entry.followups.push(FollowupItem {
        id: next_fid,
        kind: "note".into(),
        text: text.to_string(),
        anchor: String::new(),
        source_run: latest_id,
        done: false,
        created_at: now_iso.clone(),
        done_at: None,
    });
    let added_index = entry.followups.len();
    if entry.state == "done" {
        entry.set_state("verify", &now_iso);
    } else {
        entry.updated_at = now_iso;
    }
    let chain = work_item_to_chain_notes(entry, all).unwrap();
    save_raw(&state, &items)?;
    drop(_guard);
    refresh_index_for_chain(&chain, run_opt, all);
    Ok((chain, added_index))
}

pub fn note_done_for_run(
    run_opt: Option<&Path>,
    cleaned_run_id: Option<&str>,
    all_flag: bool,
    index_args: &[String],
    all: &[PathBuf],
) -> Res<Option<notes::ChainNotes>> {
    let state = state_dir();
    fs::create_dir_all(&state).map_err(|e| e.to_string())?;
    let _guard = crate::locks::acquire_state(&state).map_err(|e| e.to_string())?;
    let mut items = load_raw(&state);
    let _ = migrate_legacy_locked(&state, &mut items);
    let now_iso = iso();

    let pos = if let Some(run) = run_opt {
        let (root_id, _, members, _) = notes::chain_info_for(run, all);
        items.iter().position(|w| {
            !w.followups.is_empty()
                && ((!w.note_root.is_empty() && w.note_root == root_id)
                    || members.iter().any(|m| w.matches_run(m)))
        })
    } else if let Some(cid) = cleaned_run_id {
        items
            .iter()
            .position(|w| !w.followups.is_empty() && w.matches_run(cid))
    } else {
        None
    };

    let Some(pos) = pos else {
        return Ok(None);
    };

    let entry = &mut items[pos];
    let pending_indices: Vec<usize> = entry
        .followups
        .iter()
        .enumerate()
        .filter(|(_, f)| !f.done)
        .map(|(i, _)| i)
        .collect();

    if pending_indices.is_empty() {
        let chain = work_item_to_chain_notes(entry, all).unwrap();
        return Ok(Some(chain));
    }

    let to_mark: Vec<usize> = if all_flag {
        pending_indices
    } else if !index_args.is_empty() {
        let total = entry.followups.len();
        let mut chosen = Vec::new();
        for raw in index_args {
            let idx = raw.parse::<usize>().map_err(|_| {
                format!("invalid note index '{raw}': expected integer 1..={total} or --all")
            })?;
            if idx == 0 || idx > total {
                return Err(format!("note index {idx} out of range (valid: 1..={total})"));
            }
            chosen.push(idx - 1);
        }
        chosen
    } else if pending_indices.len() == 1 {
        pending_indices
    } else {
        let latest = entry
            .latest_run_id()
            .unwrap_or(entry.id.as_str())
            .to_string();
        let listing = entry
            .followups
            .iter()
            .enumerate()
            .map(|(i, f)| {
                let mark = if f.done { "x" } else { " " };
                format!("  {}. [{}] {} ({})", i + 1, mark, f.text, f.created_at)
            })
            .collect::<Vec<_>>()
            .join("\n");
        return Err(format!(
            "{} 有 {} 条未完成待办，请指定序号（如 delegate note {} --done 1）或 --all：\n{listing}",
            entry.title,
            pending_indices.len(),
            latest
        ));
    };

    for idx in to_mark {
        if !entry.followups[idx].done {
            entry.followups[idx].done = true;
            entry.followups[idx].done_at = Some(now_iso.clone());
        }
    }
    entry.updated_at = now_iso.clone();
    if !entry.has_open_closure() && (entry.applied || entry.cleaned) {
        entry.closed_kind = "auto".into();
        entry.close_evidence = "all notes done".into();
        entry.set_state("done", &now_iso);
    }
    let chain = work_item_to_chain_notes(entry, all).unwrap();
    save_raw(&state, &items)?;
    drop(_guard);
    refresh_index_for_chain(&chain, run_opt, all);
    Ok(Some(chain))
}

fn refresh_index_for_chain(chain: &notes::ChainNotes, run_opt: Option<&Path>, all: &[PathBuf]) {
    let mut updated = HashSet::new();
    for p in all {
        let rid = p
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        if chain.runs.iter().any(|r| r == rid) && updated.insert(p.clone()) {
            crate::index::upsert_run(p);
        }
    }
    if let Some(r) = run_opt {
        if updated.insert(r.to_path_buf()) {
            crate::index::upsert_run(r);
        }
    }
}

