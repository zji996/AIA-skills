use super::*;

// ---------------------------------------------------------------------------
// Run lookup & wait_on evaluation (zero token, pure deterministic)
// ---------------------------------------------------------------------------

pub(super) fn is_archived_run_dir(dir: &Path) -> bool {
    if crate::archive::is_record(dir) {
        return true;
    }
    if dir.file_name().and_then(|n| n.to_str()) == Some("record")
        && dir
            .parent()
            .and_then(Path::parent)
            .and_then(Path::file_name)
            .and_then(|n| n.to_str())
            == Some("archive")
    {
        return true;
    }
    dir.parent()
        .and_then(Path::file_name)
        .and_then(|n| n.to_str())
        == Some(".applied")
}

/// Find a live (non-archived, non-cleaned) run directory across registered repos.
/// Never resolves `<cache>/archive/<run>/record` or legacy `<runs>/.applied/<run>`.
pub(super) fn find_live_run_dir(
    run_ref: &str,
    preferred_dirs: &BTreeMap<String, String>,
    state: &Path,
) -> Option<PathBuf> {
    if let Some(p) = preferred_dirs.get(run_ref) {
        let pb = PathBuf::from(p);
        if pb.join("meta.json").is_file() && !is_archived_run_dir(&pb) {
            return Some(pb);
        }
    }
    let mut partial_matches = Vec::new();
    for (_, runs_dir) in registered_repo_runs(state) {
        let exact = runs_dir.join(run_ref);
        if exact.join("meta.json").is_file() && !is_archived_run_dir(&exact) {
            return Some(exact);
        }
        if let Ok(rd) = fs::read_dir(&runs_dir) {
            for ent in rd.flatten() {
                let fname = ent.file_name().to_string_lossy().into_owned();
                if fname != run_ref && !fname.contains(run_ref) {
                    continue;
                }
                let p = ent.path();
                if !p.join("meta.json").is_file() || is_archived_run_dir(&p) {
                    continue;
                }
                if fname == run_ref {
                    return Some(p);
                }
                partial_matches.push(p);
            }
        }
    }
    if partial_matches.len() == 1 {
        return partial_matches.into_iter().next();
    }
    None
}

pub(super) fn delivered_pending_files(rdir: &Path, meta: &Value, sum: &Value) -> u64 {
    if let Some(pending) = sum.get("pendingChanges").filter(|v| v.is_object()) {
        return pending["files"].as_u64().unwrap_or(0);
    }
    let own = sum["changes"]["files"].as_u64().unwrap_or(0);
    if own > 0 {
        return own;
    }
    if meta["worktree"].is_object() {
        if let Some(parent_dir) = rdir.parent() {
            let all = runs::all_runs_in(parent_dir);
            let chain_f = runs::chain_pending_apply_files_opts(rdir, meta, sum, &all, false);
            if chain_f > 0 {
                return chain_f as u64;
            }
        }
    }
    0
}

pub(super) fn is_zero_change_delivered(rdir: &Path, meta: &Value, sum: &Value) -> bool {
    runs::state(rdir) == "delivered"
        && s(meta, "mode") == "write"
        && !rdir.join(".applied").exists()
        && !rdir.join(".applied-cleaned").exists()
        && delivered_pending_files(rdir, meta, sum) == 0
}

pub(super) fn run_slug_part(rid: &str) -> Option<&str> {
    let (_, rest) = rid.split_once('-')?;
    let (_, slug) = rest.split_once('-')?;
    (!slug.is_empty()).then_some(slug)
}

pub(super) fn find_run_dir(run_ref: &str, preferred_dirs: &BTreeMap<String, String>, state: &Path) -> Option<PathBuf> {
    if let Some(p) = find_live_run_dir(run_ref, preferred_dirs, state) {
        return Some(p);
    }
    if let Ok(p) = runs::resolve_head(run_ref) {
        if p.join("meta.json").is_file() {
            return Some(p);
        }
    }
    None
}

/// Resolve a user-supplied run reference (with optional `R:` prefix) across live runs in the
/// current repository and all registered repositories. Supports full run IDs, unique prefixes
/// (on either the full run ID or its trailing slug), unique names, and unique substrings.
pub(super) fn resolve_run_ref_checked(raw: &str, state: &Path) -> Res<PathBuf> {
    let needle = raw.strip_prefix("R:").unwrap_or(raw).trim();
    if needle.is_empty() {
        return Err(format!(
            "work item or run '{raw}' not found (list with: delegate work --all)"
        ));
    }

    let mut all_dirs: Vec<(String, PathBuf)> = Vec::new();
    let mut seen_canon: HashSet<PathBuf> = HashSet::new();
    let mut push_dir = |p: PathBuf| {
        if !p.join("meta.json").is_file() || is_archived_run_dir(&p) {
            return;
        }
        let canon = fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
        if !seen_canon.insert(canon) {
            return;
        }
        let fname = p
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        if !fname.is_empty() {
            all_dirs.push((fname, p));
        }
    };

    for p in runs::all_runs() {
        push_dir(p);
    }
    for p in crate::launch::machine_runs(state) {
        push_dir(p);
    }
    for (_, runs_dir) in registered_repo_runs(state) {
        if let Ok(rd) = fs::read_dir(&runs_dir) {
            for ent in rd.flatten() {
                push_dir(ent.path());
            }
        }
    }

    // 1. Exact directory name or meta.run match
    for (fname, p) in &all_dirs {
        if fname == needle {
            return Ok(p.clone());
        }
    }
    // 2. Exact meta.name match
    let exact_name: Vec<&(String, PathBuf)> = all_dirs
        .iter()
        .filter(|(_, p)| s(&json(p.join("meta.json")), "name") == needle)
        .collect();
    if exact_name.len() == 1 {
        return Ok(exact_name[0].1.clone());
    }
    // 3. Unique prefix match on full run id OR trailing slug
    let prefix_matches: Vec<&(String, PathBuf)> = all_dirs
        .iter()
        .filter(|(fname, _)| {
            fname.starts_with(needle)
                || run_slug_part(fname).is_some_and(|sl| sl.starts_with(needle))
        })
        .collect();
    if prefix_matches.len() == 1 {
        return Ok(prefix_matches[0].1.clone());
    }
    if prefix_matches.len() > 1 {
        let preview: Vec<&str> = prefix_matches
            .iter()
            .take(4)
            .map(|(f, _)| f.as_str())
            .collect();
        return Err(format!(
            "ambiguous run prefix '{raw}' ({} matches: {}; pass a longer prefix or full run id)",
            prefix_matches.len(),
            preview.join(", ")
        ));
    }
    // 4. Unique substring match on directory name
    let sub_matches: Vec<&(String, PathBuf)> = all_dirs
        .iter()
        .filter(|(fname, _)| fname.contains(needle))
        .collect();
    if sub_matches.len() == 1 {
        return Ok(sub_matches[0].1.clone());
    }
    if sub_matches.len() > 1 {
        let preview: Vec<&str> = sub_matches
            .iter()
            .take(4)
            .map(|(f, _)| f.as_str())
            .collect();
        return Err(format!(
            "ambiguous run reference '{raw}' ({} matches: {}; pass a longer prefix or full run id)",
            sub_matches.len(),
            preview.join(", ")
        ));
    }
    // 5. Fallback to runs::resolve_head (handles archived/local refs)
    if let Ok(p) = runs::resolve_head(needle) {
        if p.join("meta.json").is_file() {
            return Ok(p);
        }
    }
    Err(format!(
        "work item or run '{raw}' not found (list with: delegate work --all)"
    ))
}

pub(super) fn run_id_matches(candidate: &str, needle: &str) -> bool {
    if candidate.is_empty() || needle.is_empty() {
        return false;
    }
    candidate == needle
        || candidate.ends_with(&format!("-{needle}"))
        || candidate.ends_with(needle)
        || (needle.len() >= 4 && candidate.contains(needle))
}

pub(super) fn history_files_for_state(state: &Path, extra_repo: Option<&str>) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut add = |p: PathBuf| {
        if p.is_file() {
            let k = fs::canonicalize(&p).unwrap_or(p);
            if seen.insert(k.clone()) {
                dirs.push(k);
            }
        }
    };
    if let Some(rp) = extra_repo.filter(|x| !x.is_empty()) {
        add(Path::new(rp).join(".local/run/delegate/history.jsonl"));
    }
    add(runs_root().join("history.jsonl"));
    for (repo, runs_dir) in registered_repo_runs(state) {
        add(runs_dir.join("history.jsonl"));
        add(repo.join(".local/run/delegate/history.jsonl"));
    }
    let state_hist_dir = state.join("history");
    if let Ok(rd) = fs::read_dir(&state_hist_dir) {
        for ent in rd.flatten() {
            let p = ent.path();
            if p.is_dir() {
                add(p.join("history.jsonl"));
            }
        }
    }
    dirs
}

#[derive(Clone, Debug, Default)]
pub(super) struct FoldedHistoryRun {
    pub(super) run: String,
    pub(super) name: String,
    pub(super) state: String,
    pub(super) question: bool,
    pub(super) source_root: String,
    pub(super) applied_at: String,
    pub(super) applied_head: String,
    pub(super) replied_at: String,
    pub(super) children: Vec<String>,
    pub(super) last_line: usize,
}

pub(super) fn folded_history_for_run(
    run_ref: &str,
    state: &Path,
    repo_hint: Option<&str>,
) -> Option<FoldedHistoryRun> {
    let needle = run_ref.trim();
    if needle.is_empty() {
        return None;
    }
    for hist_path in history_files_for_state(state, repo_hint) {
        let Ok(f) = OpenOptions::new().read(true).open(&hist_path) else {
            continue;
        };
        let mut by_run: HashMap<String, FoldedHistoryRun> = HashMap::new();
        let mut parent_links: Vec<(String, String, usize)> = Vec::new();
        for (line_idx, line) in BufReader::new(f).lines().map_while(Result::ok).enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            let rid = s(&v, "run").trim();
            if rid.is_empty() {
                continue;
            }
            let parent = s(&v, "parent").trim();
            if !parent.is_empty() {
                parent_links.push((parent.to_string(), rid.to_string(), line_idx));
            }
            let entry = by_run.entry(rid.to_string()).or_insert_with(|| FoldedHistoryRun {
                run: rid.to_string(),
                ..Default::default()
            });
            entry.last_line = line_idx;
            if !s(&v, "sourceRoot").is_empty() {
                entry.source_root = s(&v, "sourceRoot").to_string();
            } else if entry.source_root.is_empty() && !s(&v, "repo").is_empty() {
                entry.source_root = s(&v, "repo").to_string();
            }
            match s(&v, "event") {
                "" | "finish" => {
                    if !s(&v, "name").is_empty() {
                        entry.name = s(&v, "name").to_string();
                    }
                    if !s(&v, "state").is_empty() {
                        entry.state = s(&v, "state").to_string();
                    }
                    if v.get("question").is_some() {
                        entry.question = b(&v, "question");
                    }
                    if !s(&v, "appliedAt").is_empty() {
                        entry.applied_at = s(&v, "appliedAt").to_string();
                    }
                    if !s(&v, "appliedHead").is_empty() {
                        entry.applied_head = s(&v, "appliedHead").to_string();
                    }
                    if !s(&v, "repliedAt").is_empty() {
                        entry.replied_at = s(&v, "repliedAt").to_string();
                    }
                    let rb = s(&v, "repliedBy").trim();
                    if !rb.is_empty() && !entry.children.iter().any(|c| c == rb) {
                        entry.children.push(rb.to_string());
                    }
                }
                "apply" => {
                    if !s(&v, "appliedAt").is_empty() {
                        entry.applied_at = s(&v, "appliedAt").to_string();
                    }
                    if !s(&v, "appliedHead").is_empty() {
                        entry.applied_head = s(&v, "appliedHead").to_string();
                    }
                }
                "reply" => {
                    if !s(&v, "at").is_empty() {
                        entry.replied_at = s(&v, "at").to_string();
                    }
                    let child = s(&v, "child").trim();
                    if !child.is_empty() && !entry.children.iter().any(|c| c == child) {
                        entry.children.push(child.to_string());
                    }
                }
                _ => {}
            }
        }
        // Synthesize parent -> children strictly by exact `parent` run ID so unrelated runs never mix.
        for (parent, child, line_idx) in parent_links {
            let p = by_run.entry(parent.clone()).or_insert_with(|| FoldedHistoryRun {
                run: parent,
                last_line: line_idx,
                ..Default::default()
            });
            if !p.children.contains(&child) {
                p.children.push(child);
            }
        }
        if let Some(exact) = by_run.get(needle) {
            return Some(exact.clone());
        }
        if let Some(by_name) = by_run
            .values()
            .filter(|e| e.name == needle)
            .max_by(|a, b| a.last_line.cmp(&b.last_line).then_with(|| a.run.cmp(&b.run)))
        {
            return Some(by_name.clone());
        }
        if let Some(by_loose) = by_run
            .values()
            .filter(|e| run_id_matches(&e.run, needle))
            .max_by(|a, b| a.last_line.cmp(&b.last_line).then_with(|| a.run.cmp(&b.run)))
        {
            return Some(by_loose.clone());
        }
    }
    None
}

pub(super) fn history_entry_for_run(run_ref: &str, state: &Path, repo_hint: Option<&str>) -> Option<Value> {
    for hist_path in history_files_for_state(state, repo_hint) {
        let Ok(f) = OpenOptions::new().read(true).open(&hist_path) else {
            continue;
        };
        let mut matched: Option<Value> = None;
        for line in BufReader::new(f).lines().map_while(Result::ok) {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            let rid = s(&v, "run");
            let name = s(&v, "name");
            if run_id_matches(rid, run_ref) || name == run_ref {
                matched = Some(v);
            }
        }
        if matched.is_some() {
            return matched;
        }
    }
    None
}

struct ArchiveDirIndex {
    root: PathBuf,
    dir_mtime: Option<(i64, i64)>,
    entries: Vec<String>,
}

fn archive_dir_mtime(arch_root: &Path) -> Option<(i64, i64)> {
    use std::os::unix::fs::MetadataExt;
    let m = fs::metadata(arch_root).ok()?;
    Some((m.mtime(), m.mtime_nsec()))
}

/// Find archived run record directory under `<cache>/archive/<run>/record`.
/// Uses a directory-mtime-keyed index so repeated lookups never re-scan the archive root
/// unless `<cache>/archive` itself changes.
pub(super) fn find_archived_record(run_ref: &str) -> Option<PathBuf> {
    let arch_root = cache_dir().join("archive");
    let exact = arch_root.join(run_ref).join("record");
    if exact.join("meta.json").is_file() {
        return Some(exact);
    }
    let cur_mtime = archive_dir_mtime(&arch_root)?;
    static ARCHIVE_INDEX: std::sync::OnceLock<std::sync::Mutex<Option<ArchiveDirIndex>>> =
        std::sync::OnceLock::new();
    let lock = ARCHIVE_INDEX.get_or_init(|| std::sync::Mutex::new(None));
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let need_rebuild = match guard.as_ref() {
        Some(idx) => idx.root != arch_root || idx.dir_mtime != Some(cur_mtime),
        None => true,
    };
    if need_rebuild {
        let rd = fs::read_dir(&arch_root).ok()?;
        let entries: Vec<String> = rd
            .flatten()
            .map(|ent| ent.file_name().to_string_lossy().into_owned())
            .collect();
        *guard = Some(ArchiveDirIndex {
            root: arch_root.clone(),
            dir_mtime: Some(cur_mtime),
            entries,
        });
    }
    let idx = guard.as_ref()?;
    let mut matches = Vec::new();
    for dir_name in &idx.entries {
        if !run_id_matches(dir_name, run_ref) {
            continue;
        }
        let rec = arch_root.join(dir_name).join("record");
        if rec.join("meta.json").is_file() {
            matches.push(rec);
        }
    }
    (matches.len() == 1).then(|| matches.remove(0))
}

pub(super) fn is_meta_replied(meta: &Value) -> bool {
    !s(meta, "repliedAt").trim().is_empty()
        || !s(meta, "repliedBy").trim().is_empty()
        || !s(meta, "continuedBy").trim().is_empty()
        || !s(meta, "supersededBy").trim().is_empty()
}

pub(super) fn is_applied_marker_superseded(dir: &Path) -> bool {
    let marker = dir.join(".applied");
    marker.exists() && !s(&json(&marker), "supersededBy").trim().is_empty()
}

/// If `w` is a work item auto-closed strictly because its run was replied to (`replied -> <child>`
/// or `replied <parent>`), return the run ref that downstream `work_applied:<Wxx>` checks must follow.
pub(crate) fn replied_auto_close_target(w: &WorkItem) -> Option<String> {
    if w.state != "done" || w.closed_kind != "auto" || w.applied {
        return None;
    }
    let ev = w.close_evidence.trim();
    if let Some(child) = ev.strip_prefix("replied -> ").map(str::trim).filter(|c| !c.is_empty()) {
        return Some(child.to_string());
    }
    if let Some(parent) = ev.strip_prefix("replied ").map(str::trim).filter(|p| !p.is_empty()) {
        return Some(parent.to_string());
    }
    if ev.starts_with("replied") {
        return w.latest_run_id().map(str::to_string);
    }
    None
}

pub(crate) fn is_replied_auto_closed(w: &WorkItem) -> bool {
    replied_auto_close_target(w).is_some()
}

pub(super) fn run_conflict_markers_from_summary(sum: &Value) -> Vec<String> {
    strings(&sum["conflictMarkers"])
}

pub(super) fn run_conflict_markers(dir: &Path) -> Vec<String> {
    run_conflict_markers_from_summary(&json(dir.join("summary.json")))
}

pub(super) fn run_has_conflict_markers(dir: &Path) -> bool {
    !run_conflict_markers(dir).is_empty()
}

pub(super) fn is_single_run_dir_applied(dir: &Path) -> bool {
    let meta = json(dir.join("meta.json"));
    if is_meta_replied(&meta) || is_applied_marker_superseded(dir) || run_has_conflict_markers(dir) {
        return false;
    }
    if dir.join(".applied").exists() || dir.join(".applied-cleaned").exists() {
        return true;
    }
    if !s(&meta, "appliedAt").is_empty() {
        return true;
    }
    !runs::active(&runs::state(dir))
        && crate::worktree::is_applied_in_repo_readonly(dir, &meta)
}

/// Collect strict descendants of `dir` in its reply/rework chain, ordered chronologically
/// (matching `runs::chain_rounds`). Strictly read-only, zero git subprocesses, zero locks.
pub(crate) fn run_descendants_chronological(dir: &Path) -> Vec<PathBuf> {
    let chain = runs::chain_rounds(dir);
    if chain.len() <= 1 {
        return Vec::new();
    }
    let id_of = |d: &Path| -> String {
        let m = json(d.join("meta.json"));
        let r = s(&m, "run");
        if !r.is_empty() {
            r.to_string()
        } else {
            d.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        }
    };
    let root_id = id_of(dir);
    if root_id.is_empty() {
        return Vec::new();
    }
    let mut children_of: HashMap<String, Vec<String>> = HashMap::new();
    for r in &chain {
        let m = json(r.join("meta.json"));
        let rid = id_of(r);
        let par = s(&m, "parent").to_string();
        if !rid.is_empty() && !par.is_empty() {
            children_of.entry(par).or_default().push(rid);
        }
    }
    let mut desc_ids: HashSet<String> = HashSet::new();
    let mut stack: Vec<String> = vec![root_id];
    while let Some(cur) = stack.pop() {
        if let Some(kids) = children_of.get(&cur) {
            for kid in kids {
                if desc_ids.insert(kid.clone()) {
                    stack.push(kid.clone());
                }
            }
        }
    }
    if desc_ids.is_empty() {
        return Vec::new();
    }
    chain
        .into_iter()
        .filter(|r| desc_ids.contains(&id_of(r)))
        .collect()
}

fn live_children_of_run_id(parent_id: &str, state: &Path) -> Vec<PathBuf> {
    let needle = parent_id.trim();
    if needle.is_empty() {
        return Vec::new();
    }
    let mut seen_canon: HashSet<PathBuf> = HashSet::new();
    let mut found: Vec<(u64, String, PathBuf)> = Vec::new();
    let mut inspect = |p: PathBuf| {
        if !p.join("meta.json").is_file() || is_archived_run_dir(&p) {
            return;
        }
        let canon = fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
        if !seen_canon.insert(canon) {
            return;
        }
        let meta = json(p.join("meta.json"));
        let par = s(&meta, "parent").trim();
        if !par.is_empty() && (par == needle || run_id_matches(par, needle)) {
            let ns = meta["startedNs"].as_u64().unwrap_or(0);
            let id = events::run_id_for(&p, &meta);
            found.push((ns, id, p));
        }
    };
    for r in runs::all_runs() {
        inspect(r);
    }
    for (_, runs_dir) in registered_repo_runs(state) {
        if let Ok(rd) = fs::read_dir(&runs_dir) {
            for ent in rd.flatten() {
                inspect(ent.path());
            }
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    found.into_iter().map(|(_, _, p)| p).collect()
}

#[derive(Clone, Debug)]
pub(super) enum ChainTailResolution {
    Live {
        dir: PathBuf,
        #[allow(dead_code)]
        run_id: String,
        any_descendant_active: bool,
        walked_reply: bool,
    },
    NonLive {
        run_id: String,
        superseded_unknown_child: bool,
        walked_reply: bool,
    },
}

/// Follow `run_ref` forward along its reply/rework chain (live directories, `repliedBy`,
/// archived `meta.json`, and `history.jsonl` reply/parent edges) to the latest round.
/// Strictly read-only, zero git subprocesses, zero locks.
pub(super) fn resolve_reply_chain_tail(
    run_ref: &str,
    state: &Path,
    repo_hint: Option<&str>,
) -> ChainTailResolution {
    let empty_dirs = BTreeMap::new();
    let mut cur_ref = run_ref.trim().to_string();
    let mut visited: HashSet<String> = HashSet::new();
    let mut any_descendant_active = false;
    let mut walked_reply = false;

    for _ in 0..64 {
        if cur_ref.is_empty() {
            break;
        }
        let live_dir = find_live_run_dir(&cur_ref, &empty_dirs, state).or_else(|| {
            runs::resolve_head(&cur_ref)
                .ok()
                .filter(|p| p.join("meta.json").is_file() && !is_archived_run_dir(p))
        });

        if let Some(dir) = live_dir {
            let meta = json(dir.join("meta.json"));
            let cur_id = events::run_id_for(&dir, &meta);
            let canonical_id = if cur_id.is_empty() {
                cur_ref.clone()
            } else {
                cur_id
            };
            visited.insert(cur_ref.clone());
            visited.insert(canonical_id.clone());

            let descendants = run_descendants_chronological(&dir);
            if !descendants.is_empty() {
                if descendants.iter().any(|d| runs::active(&runs::state(d))) {
                    any_descendant_active = true;
                }
                if let Some(latest) = descendants.last() {
                    let lm = json(latest.join("meta.json"));
                    let next_id = events::run_id_for(latest, &lm);
                    if !next_id.is_empty() && !visited.contains(&next_id) {
                        walked_reply = true;
                        cur_ref = next_id;
                        continue;
                    }
                    return ChainTailResolution::Live {
                        dir: latest.clone(),
                        run_id: next_id,
                        any_descendant_active,
                        walked_reply: true,
                    };
                }
            }

            let replied_by = s(&meta, "repliedBy").trim().to_string();
            if !replied_by.is_empty() && !visited.contains(&replied_by) {
                walked_reply = true;
                cur_ref = replied_by;
                continue;
            }

            let extra_live = live_children_of_run_id(&canonical_id, state);
            if !extra_live.is_empty() {
                if extra_live.iter().any(|d| runs::active(&runs::state(d))) {
                    any_descendant_active = true;
                }
                if let Some(latest) = extra_live.last() {
                    let lm = json(latest.join("meta.json"));
                    let next_id = events::run_id_for(latest, &lm);
                    if !next_id.is_empty() && !visited.contains(&next_id) {
                        walked_reply = true;
                        cur_ref = next_id;
                        continue;
                    }
                }
            }

            if let Some(h) = folded_history_for_run(&canonical_id, state, repo_hint) {
                if let Some(next_child) = h.children.iter().rev().find(|c| !visited.contains(*c)) {
                    walked_reply = true;
                    cur_ref = next_child.clone();
                    continue;
                }
            }

            if is_meta_replied(&meta) || is_applied_marker_superseded(&dir) {
                return ChainTailResolution::NonLive {
                    run_id: canonical_id,
                    superseded_unknown_child: true,
                    walked_reply: true,
                };
            }

            return ChainTailResolution::Live {
                dir,
                run_id: canonical_id,
                any_descendant_active,
                walked_reply,
            };
        }

        // Not found as a live directory: check archived record, live children, and history.
        let arch = find_archived_record(&cur_ref);
        let arch_meta = arch.as_ref().map(|a| json(a.join("meta.json")));
        let canonical_id = arch
            .as_ref()
            .and_then(|a| {
                let id = events::run_id_for(a, arch_meta.as_ref()?);
                (!id.is_empty()).then_some(id)
            })
            .unwrap_or_else(|| cur_ref.clone());
        visited.insert(cur_ref.clone());
        visited.insert(canonical_id.clone());

        let live_kids = live_children_of_run_id(&canonical_id, state);
        if !live_kids.is_empty() {
            if live_kids.iter().any(|d| runs::active(&runs::state(d))) {
                any_descendant_active = true;
            }
            if let Some(latest) = live_kids.last() {
                let lm = json(latest.join("meta.json"));
                let next_id = events::run_id_for(latest, &lm);
                if !next_id.is_empty() && !visited.contains(&next_id) {
                    walked_reply = true;
                    cur_ref = next_id;
                    continue;
                }
            }
        }

        if let Some(ref am) = arch_meta {
            let rb = s(am, "repliedBy").trim();
            if !rb.is_empty() && !visited.contains(rb) {
                walked_reply = true;
                cur_ref = rb.to_string();
                continue;
            }
        }

        let hist = folded_history_for_run(&canonical_id, state, repo_hint);
        if let Some(ref h) = hist {
            if let Some(next_child) = h.children.iter().rev().find(|c| !visited.contains(*c)) {
                walked_reply = true;
                cur_ref = next_child.clone();
                continue;
            }
        }

        let superseded_unknown_child = arch_meta.as_ref().is_some_and(is_meta_replied)
            || arch.as_ref().is_some_and(|a| is_applied_marker_superseded(a))
            || hist
                .as_ref()
                .is_some_and(|h| !h.replied_at.is_empty() || !h.children.is_empty());

        return ChainTailResolution::NonLive {
            run_id: canonical_id,
            superseded_unknown_child,
            walked_reply,
        };
    }

    ChainTailResolution::NonLive {
        run_id: cur_ref,
        superseded_unknown_child: true,
        walked_reply,
    }
}

/// Pure deterministic read-only check: has `run_ref` (specifically the latest round of its
/// reply/rework chain) been applied? Never writes files or acquires locks.
pub fn is_run_applied(run_ref: &str, state: &Path, repo_hint: Option<&str>) -> bool {
    match resolve_reply_chain_tail(run_ref, state, repo_hint) {
        ChainTailResolution::Live {
            dir,
            any_descendant_active,
            ..
        } => {
            if any_descendant_active || runs::active(&runs::state(&dir)) {
                return false;
            }
            is_single_run_dir_applied(&dir)
        }
        ChainTailResolution::NonLive {
            superseded_unknown_child: true,
            ..
        } => false,
        ChainTailResolution::NonLive {
            run_id,
            superseded_unknown_child: false,
            ..
        } => {
            if let Some(arch) = find_archived_record(&run_id) {
                let meta = json(arch.join("meta.json"));
                if is_meta_replied(&meta)
                    || is_applied_marker_superseded(&arch)
                    || run_has_conflict_markers(&arch)
                {
                    return false;
                }
                if arch.join(".applied").exists() || arch.join(".applied-cleaned").exists() {
                    return true;
                }
                if !s(&meta, "appliedAt").is_empty() {
                    return true;
                }
                if crate::worktree::is_applied_in_repo_readonly(&arch, &meta) {
                    return true;
                }
            }
            if let Some(h) = folded_history_for_run(&run_id, state, repo_hint) {
                if !h.replied_at.is_empty() || !h.children.is_empty() {
                    return false;
                }
                if !h.applied_at.is_empty() {
                    return true;
                }
            }
            // Fallback: check events.jsonl for `applied` event matching the chain tail `run_id`.
            let ev_path = state.join("events.jsonl");
            if let Ok(f) = OpenOptions::new().read(true).open(ev_path) {
                for line in BufReader::new(f).lines().map_while(Result::ok) {
                    let trimmed = line.trim();
                    if trimmed.is_empty() || !trimmed.contains("\"applied\"") {
                        continue;
                    }
                    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                        if s(&v, "kind") == "applied"
                            && s(&v, "supersededBy").is_empty()
                            && s(&v["payload"], "supersededBy").is_empty()
                            && run_id_matches(s(&v, "run"), &run_id)
                        {
                            return true;
                        }
                    }
                }
            }
            false
        }
    }
}

/// Pure deterministic check: has `run_ref` (specifically the latest round of its
/// reply/rework chain) delivered cleanly?
pub fn is_run_delivered(run_ref: &str, state: &Path, repo_hint: Option<&str>) -> bool {
    match resolve_reply_chain_tail(run_ref, state, repo_hint) {
        ChainTailResolution::Live {
            dir,
            any_descendant_active,
            ..
        } => {
            if any_descendant_active {
                return false;
            }
            matches!(
                dag_queue::evaluate_run_dir(&dir),
                dag_queue::UpstreamVerdict::Satisfied
            )
        }
        ChainTailResolution::NonLive {
            superseded_unknown_child: true,
            ..
        } => false,
        ChainTailResolution::NonLive {
            run_id,
            superseded_unknown_child: false,
            ..
        } => {
            if let Some(arch) = find_archived_record(&run_id) {
                return matches!(
                    dag_queue::evaluate_run_dir(&arch),
                    dag_queue::UpstreamVerdict::Satisfied
                );
            }
            if let Some(h) = folded_history_for_run(&run_id, state, repo_hint) {
                if !h.replied_at.is_empty() || !h.children.is_empty() {
                    return false;
                }
                return matches!(h.state.as_str(), "delivered" | "answered") && !h.question;
            }
            false
        }
    }
}

