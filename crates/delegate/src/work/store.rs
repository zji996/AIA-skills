use super::*;

pub fn work_path(state: &Path) -> PathBuf {
    state.join("work.jsonl")
}

fn work_seq_path(state: &Path) -> PathBuf {
    state.join("work.seq")
}

pub(super) fn work_migrations_path(state: &Path) -> PathBuf {
    state.join("work-migrations.json")
}

pub fn short_repo_name(repo: &str) -> &str {
    if repo.is_empty() {
        return "-";
    }
    Path::new(repo)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(repo)
}

pub fn current_repo_str() -> String {
    let cwd = std::env::current_dir().unwrap_or_default();
    if let Some(top) = git_top(&cwd) {
        return fs::canonicalize(&top)
            .unwrap_or(top)
            .to_string_lossy()
            .into_owned();
    }
    if !cwd.as_os_str().is_empty() {
        return fs::canonicalize(&cwd)
            .unwrap_or(cwd)
            .to_string_lossy()
            .into_owned();
    }
    String::new()
}

pub(super) fn parse_prefixed_num(id: &str, upper: char, lower: char) -> Option<u64> {
    let rest = id.strip_prefix(upper).or_else(|| id.strip_prefix(lower))?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.parse::<u64>().ok()
}

fn parse_work_num(id: &str) -> Option<u64> {
    parse_prefixed_num(id, 'W', 'w')
}

pub fn normalize_work_id(raw: &str) -> Option<String> {
    if raw.contains(['\n', '\r', '\0']) {
        return None;
    }
    let t = raw.trim();
    if let Some(n) = parse_prefixed_num(t, 'W', 'w') {
        return Some(format!("W{n:03}"));
    }
    if let Some(n) = parse_prefixed_num(t, 'Q', 'q') {
        return Some(format!("Q{n:02}"));
    }
    if let Some(n) = parse_prefixed_num(t, 'D', 'd') {
        return Some(format!("D{n:03}"));
    }
    None
}

pub(super) fn validate_run_ref(raw: &str, flag: &str) -> Res<String> {
    if raw.contains(['\n', '\r', '\0']) {
        return Err(format!(
            "invalid run id in {flag}: {:?} (must be a single-line run id without newlines)",
            raw
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(format!(
            "invalid run id in {flag}: '{trimmed}' (expected run id with ASCII letters/digits/._-)"
        ));
    }
    Ok(trimmed.to_string())
}

pub(super) fn validate_owner_ref(raw: &str, flag: &str) -> Res<String> {
    if raw.contains(['\n', '\r', '\0']) {
        return Err(format!(
            "invalid owner ref in {flag}: {:?} (must not contain newlines)",
            raw
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("{flag} requires a non-empty ref (e.g. Q18, D002)"));
    }
    if let Some(norm) = normalize_work_id(trimmed) {
        if !is_owner_id(&norm) {
            return Err(format!(
                "invalid owner ref in {flag}: '{trimmed}' (expected Qxx/Dxxx, not work id '{norm}')"
            ));
        }
        return Ok(norm);
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        || !trimmed.as_bytes()[0].is_ascii_alphabetic()
    {
        return Err(format!(
            "invalid owner ref in {flag}: '{trimmed}' (expected Qxx, Dxxx, or ASCII owner ref)"
        ));
    }
    Ok(trimmed.to_string())
}

pub(super) fn is_owner_id(id: &str) -> bool {
    let t = id.trim();
    parse_prefixed_num(t, 'Q', 'q').is_some() || parse_prefixed_num(t, 'D', 'd').is_some()
}

pub(super) fn next_owner_id(items: &[WorkItem], kind: &str) -> String {
    if kind == "direction" {
        let max_d = items
            .iter()
            .filter_map(|it| parse_prefixed_num(&it.id, 'D', 'd'))
            .max()
            .unwrap_or(0);
        format!("D{:03}", max_d.saturating_add(1))
    } else {
        let max_q = items
            .iter()
            .filter_map(|it| parse_prefixed_num(&it.id, 'Q', 'q'))
            .max()
            .unwrap_or(0);
        format!("Q{:02}", max_q.saturating_add(1))
    }
}

fn next_id_impl(state: &Path, items: &[WorkItem], persist: bool) -> String {
    let from_seq = read(work_seq_path(state)).trim().parse::<u64>().unwrap_or(0);
    let from_items = items
        .iter()
        .filter_map(|it| parse_work_num(&it.id))
        .max()
        .unwrap_or(0);
    let next = from_seq.max(from_items).saturating_add(1);
    if persist {
        let _ = write(work_seq_path(state), format!("{next}\n"));
    }
    format!("W{next:03}")
}

pub(super) fn next_id_locked(state: &Path, items: &[WorkItem]) -> String {
    next_id_impl(state, items, true)
}

fn load_raw_unmigrated(state: &Path) -> Vec<WorkItem> {
    let path = work_path(state);
    let Ok(f) = OpenOptions::new().read(true).open(path) else {
        return Vec::new();
    };
    let reader = BufReader::new(f);
    let mut items = Vec::new();
    for line in reader.lines().map_while(Result::ok) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            if let Some(item) = WorkItem::from_value(&v) {
                items.push(item);
            }
        }
    }
    items
}

struct ManualMigrationRecord {
    id: String,
    repo: String,
    removed: Vec<String>,
    state: String,
}

fn strip_legacy_manual_waits(
    state: &Path,
    items: &mut [WorkItem],
    prefetch: Option<&ReconcilePrefetch>,
) -> Vec<ManualMigrationRecord> {
    let now_epoch = epoch() as i64;
    let now_iso = iso();
    let snapshot: Vec<WorkItem> = items.to_vec();
    let mut records = Vec::new();

    for item in items.iter_mut() {
        let mut removed = Vec::new();
        let mut kept = Vec::new();
        for cond in item.wait_on.drain(..) {
            if cond.starts_with("manual:") {
                removed.push(cond);
            } else {
                kept.push(cond);
            }
        }
        item.wait_on = kept;
        if removed.is_empty() {
            continue;
        }

        let base_fid = item.followups.iter().map(|f| f.id).max().unwrap_or(0);
        for (idx, raw) in removed.iter().enumerate() {
            let note = raw
                .strip_prefix("manual:")
                .unwrap_or(raw)
                .replace(['\n', '\r'], " ");
            let text = format!("原手动前置：{}", note.trim());
            item.followups.push(FollowupItem {
                id: base_fid + idx + 1,
                kind: "note".to_string(),
                text,
                anchor: String::new(),
                source_run: String::new(),
                done: false,
                created_at: now_iso.clone(),
                done_at: None,
            });
        }

        if item.state == "blocked" {
            let all_remaining_ok = item.wait_on.is_empty()
                || item.wait_on.iter().all(|c| {
                    evaluate_condition_with_prefetch(
                        c, item, &snapshot, state, now_epoch, prefetch,
                    )
                    .satisfied
                });
            if all_remaining_ok {
                let target_st = match &item.owner {
                    Some(ow) if ow.kind == "direction" => "active",
                    Some(_) => "attention",
                    None => "ready",
                };
                item.set_state(target_st, &now_iso);
            }
        }
        item.updated_at = now_iso.clone();
        records.push(ManualMigrationRecord {
            id: item.id.clone(),
            repo: item.repo.clone(),
            removed,
            state: item.state.clone(),
        });
    }
    records
}

fn emit_manual_migration_event(state: &Path, records: &[ManualMigrationRecord]) {
    if records.is_empty() {
        return;
    }
    let work_ids: Vec<&str> = records.iter().map(|r| r.id.as_str()).collect();
    let first_id = records[0].id.as_str();
    let first_repo = records[0].repo.as_str();
    let details: Vec<Value> = records
        .iter()
        .map(|r| {
            json!({
                "workId": r.id,
                "removed": r.removed,
                "state": r.state,
            })
        })
        .collect();
    let _ = events::emit_in(
        state,
        "",
        first_repo,
        "work_migrated",
        json!({
            "workId": first_id,
            "workIds": work_ids,
            "count": records.len(),
            "reason": "manual_wait_removed",
            "items": details,
        }),
    );
}

pub(super) fn load_raw(state: &Path) -> Vec<WorkItem> {
    let mut items = load_raw_unmigrated(state);
    let has_manual = items
        .iter()
        .any(|w| w.wait_on.iter().any(|c| c.starts_with("manual:")));
    if !has_manual {
        return items;
    }
    if crate::locks::holding_state_lock() {
        let migrated = strip_legacy_manual_waits(state, &mut items, None);
        if !migrated.is_empty() {
            let _ = save_raw(state, &items);
            emit_manual_migration_event(state, &migrated);
        }
        return items;
    }
    let prefetch = prefetch_reconcile_conditions(state, &items, &[]);
    if let Ok(_guard) = crate::locks::acquire_state(state) {
        let mut locked_items = load_raw_unmigrated(state);
        let migrated = strip_legacy_manual_waits(state, &mut locked_items, Some(&prefetch));
        if !migrated.is_empty() {
            let _ = save_raw(state, &locked_items);
        }
        drop(_guard);
        if !migrated.is_empty() {
            emit_manual_migration_event(state, &migrated);
        }
        return locked_items;
    }
    let _ = strip_legacy_manual_waits(state, &mut items, Some(&prefetch));
    items
}

pub(super) fn save_raw(state: &Path, items: &[WorkItem]) -> Res<()> {
    fs::create_dir_all(state).map_err(|e| format!("{}: {e}", state.display()))?;
    let mut max_n = read(work_seq_path(state)).trim().parse::<u64>().unwrap_or(0);
    let mut buf = String::new();
    for item in items {
        if let Some(n) = parse_work_num(&item.id) {
            max_n = max_n.max(n);
        }
        buf.push_str(&item.to_json().to_string());
        buf.push('\n');
    }
    atomic_write(work_path(state), buf).map_err(|e| format!("work.jsonl write: {e}"))?;
    let _ = atomic_write(work_seq_path(state), format!("{max_n}\n"));
    Ok(())
}

/// Parse ISO timestamp (`YYYY-MM-DDTHH:MM:SSZ`), date (`YYYY-MM-DD`), or relative duration (`4h`, `7d`).
pub fn parse_time_spec(spec: &str, now_epoch: i64) -> Res<String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err("empty time specification".into());
    }
    if iso_epoch(trimmed).is_some() {
        return Ok(trimmed.to_string());
    }
    // Date-only: YYYY-MM-DD -> YYYY-MM-DDT00:00:00Z
    if trimmed.len() == 10
        && trimmed.as_bytes()[4] == b'-'
        && trimmed.as_bytes()[7] == b'-'
    {
        let full = format!("{trimmed}T00:00:00Z");
        if iso_epoch(&full).is_some() {
            return Ok(full);
        }
    }
    // Relative positive duration: e.g. 4h, 24h, 7d, 30m
    if let Ok(secs) = seconds(trimmed) {
        let target = now_epoch.saturating_add(secs.round() as i64);
        return Ok(format_epoch(target, false, "%Y-%m-%dT%H:%M:%SZ"));
    }
    Err(format!(
        "invalid time '{spec}' (expected duration like 4h/7d, date YYYY-MM-DD, or ISO YYYY-MM-DDTHH:MM:SSZ)"
    ))
}

pub(super) fn parse_iso_or_date_epoch(value: &str) -> Option<i64> {
    if let Some(ts) = iso_epoch(value) {
        return Some(ts);
    }
    if value.len() == 10 {
        return iso_epoch(&format!("{value}T00:00:00Z"));
    }
    None
}

pub(super) fn format_age(since_iso: &str, now_epoch: i64) -> String {
    let Some(ts) = parse_iso_or_date_epoch(since_iso) else {
        return String::new();
    };
    let diff = (now_epoch - ts).max(0);
    if diff < 60 {
        format!("{diff}s")
    } else if diff < 3600 {
        format!("{}m", diff / 60)
    } else if diff < 86400 {
        format!("{}h", diff / 3600)
    } else {
        format!("{}d", diff / 86400)
    }
}

pub(super) fn clip_chars(text: &str, max_chars: usize) -> String {
    let clean = text.replace(['\n', '\r', '\t'], " ");
    let clean = clean.trim();
    if clean.chars().count() <= max_chars {
        return clean.to_string();
    }
    let take = max_chars.saturating_sub(1);
    let mut out: String = clean.chars().take(take).collect();
    out.push('…');
    out
}

// ---------------------------------------------------------------------------
// Discovery of repos / runs / history for evaluation & migration
// ---------------------------------------------------------------------------

pub(crate) fn registered_repo_runs(state: &Path) -> Vec<(PathBuf, PathBuf)> {
    let mut out: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();

    let mut push_pair = |repo: PathBuf, runs_dir: PathBuf| {
        let key = fs::canonicalize(&runs_dir).unwrap_or_else(|_| runs_dir.clone());
        if seen.insert(key.clone()) {
            out.push((repo, key));
        }
    };

    // Current repo / runs_root
    let cur_runs = runs_root();
    let cur_repo = {
        let r = current_repo_str();
        if r.is_empty() {
            cur_runs
                .parent()
                .and_then(Path::parent)
                .and_then(Path::parent)
                .map(Path::to_path_buf)
                .unwrap_or_else(|| cur_runs.clone())
        } else {
            PathBuf::from(r)
        }
    };
    push_pair(cur_repo, cur_runs);

    let doc = json(state.join("repos.json"));
    if let Some(map) = doc["repos"].as_object() {
        for entry in map.values() {
            let runs_s = s(entry, "runs");
            let repo_s = s(entry, "repo");
            if runs_s.is_empty() {
                continue;
            }
            let rdir = PathBuf::from(runs_s);
            let rrepo = if repo_s.is_empty() {
                rdir.parent()
                    .and_then(Path::parent)
                    .and_then(Path::parent)
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| rdir.clone())
            } else {
                PathBuf::from(repo_s)
            };
            push_pair(rrepo, rdir);
        }
    }
    out
}

fn file_sig(path: &Path) -> String {
    let Ok(md) = fs::metadata(path) else {
        return String::new();
    };
    let mtime = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}:{}", md.len(), mtime)
}

/// Automatically migrate legacy `<runs>/notes.json` and `<repo>/.local/delegate/deferred.tsv`
/// into `<state>/work.jsonl` once (idempotently). Never modifies `notes.json` or `deferred.tsv`.
pub(super) fn migrate_legacy_locked(state: &Path, items: &mut Vec<WorkItem>) -> bool {
    migrate_legacy_impl(state, items, true)
}

pub(super) fn migrate_legacy_impl(state: &Path, items: &mut Vec<WorkItem>, persist: bool) -> bool {
    let mig_path = work_migrations_path(state);
    let mut mig = json(&mig_path);
    if !mig.is_object() {
        mig = json!({});
    }
    let now_epoch = epoch() as i64;
    let now_iso = iso();
    let defer_hours = std::env::var("DEFER_HOURS")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| *v > 0.0 && v.is_finite())
        .unwrap_or(4.0);

    let mut changed = false;
    let mut mig_changed = false;

    for (repo_root, runs_dir) in registered_repo_runs(state) {
        let repo_str = fs::canonicalize(&repo_root)
            .unwrap_or_else(|_| repo_root.clone())
            .to_string_lossy()
            .into_owned();

        // 1. Migrate legacy `<runs>/notes.json`
        let notes_file = runs_dir.join("notes.json");
        if notes_file.is_file() {
            let key = format!("notes:{}", notes_file.display());
            let sig = file_sig(&notes_file);
            if s(&mig, &key) != sig {
                let chains = notes::load_in(&runs_dir);
                for chain in chains {
                    if chain.items.is_empty() {
                        continue;
                    }
                    // Find existing work item by note_root or any run id
                    let existing_pos = items.iter().position(|w| {
                        (!w.note_root.is_empty() && w.note_root == chain.root)
                            || chain.runs.iter().any(|r| w.matches_run(r))
                    });
                    let idx = if let Some(pos) = existing_pos {
                        pos
                    } else {
                        if chain.pending_count() == 0 {
                            continue;
                        }
                        let id = next_id_impl(state, items, persist);
                        let mut w = WorkItem {
                            id,
                            title: if chain.name.is_empty() {
                                chain.latest_run.clone()
                            } else {
                                chain.name.clone()
                            },
                            repo: repo_str.clone(),
                            state: if chain.applied || chain.cleaned {
                                "verify".to_string()
                            } else {
                                "attention".to_string()
                            },
                            created_at: now_iso.clone(),
                            updated_at: now_iso.clone(),
                            state_since: now_iso.clone(),
                            origin: "note-migration".to_string(),
                            note_root: chain.root.clone(),
                            applied: chain.applied,
                            cleaned: chain.cleaned,
                            ..Default::default()
                        };
                        for rid in &chain.runs {
                            let rdir = runs_dir.join(rid);
                            w.add_run(
                                rid,
                                rdir.is_dir().then_some(rdir.as_path()),
                                Some(&repo_str),
                            );
                        }
                        items.push(w);
                        changed = true;
                        items.len() - 1
                    };
                    let entry = &mut items[idx];
                    if entry.note_root.is_empty() {
                        entry.note_root = chain.root.clone();
                    }
                    entry.applied |= chain.applied;
                    entry.cleaned |= chain.cleaned;
                    for rid in &chain.runs {
                        let rdir = runs_dir.join(rid);
                        entry.add_run(
                            rid,
                            rdir.is_dir().then_some(rdir.as_path()),
                            Some(&repo_str),
                        );
                    }
                    for note_item in &chain.items {
                        let exists = entry
                            .followups
                            .iter()
                            .any(|f| f.text == note_item.text && f.created_at == note_item.created_at);
                        if !exists {
                            let next_fid = entry.followups.iter().map(|f| f.id).max().unwrap_or(0) + 1;
                            entry.followups.push(FollowupItem {
                                id: next_fid,
                                kind: "note".to_string(),
                                text: note_item.text.clone(),
                                anchor: notes_file.to_string_lossy().into_owned(),
                                source_run: chain.latest_run.clone(),
                                done: note_item.done,
                                created_at: note_item.created_at.clone(),
                                done_at: note_item.done_at.clone(),
                            });
                            changed = true;
                        }
                    }
                    if entry.pending_followups() > 0 && entry.state == "done" {
                        entry.set_state("verify", &now_iso);
                        changed = true;
                    }
                }
                mig[key] = json!(sig);
                mig_changed = true;
            }
        }

        // 2. Migrate legacy `<repo>/.local/delegate/deferred.tsv`
        let def_file = repo_root.join(".local/delegate/deferred.tsv");
        if def_file.is_file() {
            let key = format!("deferred:{}", def_file.display());
            let sig = file_sig(&def_file);
            if s(&mig, &key) != sig {
                let text = read(&def_file);
                let limit_secs = (defer_hours * 3600.0).round() as i64;
                for raw in text.lines() {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let cols: Vec<&str> = raw.split('\t').collect();
                    let rid = cols.first().map(|x| x.trim()).unwrap_or("");
                    if rid.is_empty() {
                        continue;
                    }
                    let reason = cols.get(1).map(|x| x.trim()).unwrap_or("延后处理");
                    let ts = cols
                        .get(2)
                        .and_then(|x| x.trim().parse::<i64>().ok())
                        .unwrap_or(now_epoch);
                    let until_epoch = ts.saturating_add(limit_secs);
                    let until_iso = format_epoch(until_epoch, false, "%Y-%m-%dT%H:%M:%SZ");
                    if until_epoch <= now_epoch {
                        // If a previously auto-migrated entry in work.jsonl now expired in deferred.tsv, sync it.
                        if let Some(pos) = items.iter().position(|w| {
                            w.origin == "deferred-migration" && w.matches_run(rid)
                        }) {
                            items[pos].defer_until = until_iso;
                            changed = true;
                        }
                        continue;
                    }
                    let run_dir = runs_dir.join(rid);
                    if run_dir.join(".applied").exists() || run_dir.join(".applied-cleaned").exists() {
                        continue;
                    }
                    if let Some(pos) = items.iter().position(|w| w.matches_run(rid)) {
                        if items[pos].state != "done" && items[pos].state != "deferred" {
                            items[pos].defer_reason = reason.to_string();
                            items[pos].defer_until = until_iso;
                            items[pos].set_state("deferred", &now_iso);
                            changed = true;
                        }
                    } else {
                        let meta = json(run_dir.join("meta.json"));
                        let title = {
                            let n = s(&meta, "name");
                            if n.is_empty() {
                                rid.to_string()
                            } else {
                                n.to_string()
                            }
                        };
                        let id = next_id_impl(state, items, persist);
                        let mut w = WorkItem {
                            id,
                            title,
                            repo: repo_str.clone(),
                            state: "deferred".to_string(),
                            defer_reason: reason.to_string(),
                            defer_until: until_iso,
                            created_at: now_iso.clone(),
                            updated_at: now_iso.clone(),
                            state_since: now_iso.clone(),
                            origin: "deferred-migration".to_string(),
                            ..Default::default()
                        };
                        w.add_run(
                            rid,
                            run_dir.is_dir().then_some(run_dir.as_path()),
                            Some(&repo_str),
                        );
                        items.push(w);
                        changed = true;
                    }
                }
                mig[key] = json!(sig);
                mig_changed = true;
            }
        }
    }

    if persist && mig_changed {
        let _ = fs::create_dir_all(state);
        let _ = write_json(&mig_path, &mig);
    }
    changed
}


/// Lock-free check: does any legacy `notes.json` or `deferred.tsv` still need migration?
pub(super) fn needs_legacy_migration(state: &Path) -> bool {
    let mig = json(work_migrations_path(state));
    for (repo_root, runs_dir) in registered_repo_runs(state) {
        let notes_file = runs_dir.join("notes.json");
        if notes_file.is_file() {
            let key = format!("notes:{}", notes_file.display());
            if s(&mig, &key) != file_sig(&notes_file) {
                return true;
            }
        }
        let def_file = repo_root.join(".local/delegate/deferred.tsv");
        if def_file.is_file() {
            let key = format!("deferred:{}", def_file.display());
            if s(&mig, &key) != file_sig(&def_file) {
                return true;
            }
        }
    }
    false
}

/// Fast check whether any work item (or legacy notes.json) has followups/notes, so `status`
/// can skip O(N) chain-note lookups on repos with zero notes.
pub fn any_notes_exist() -> bool {
    let state = state_dir();
    if let Ok(content) = fs::read_to_string(work_path(&state)) {
        if content.contains("\"followups\":[{") {
            return true;
        }
    }
    runs_root().join("notes.json").is_file()
}

/// Pure read-only snapshot of work items (strictly zero locks, zero disk writes, zero side effects).
/// Reads the atomically-renamed `work.jsonl` directly, merges any un-migrated legacy `notes.json` /
/// `deferred.tsv` in memory only, and evaluates state transitions in memory.
#[allow(dead_code)]
pub fn load_readonly() -> Vec<WorkItem> {
    load_readonly_in(&state_dir())
}

#[cfg(test)]
pub fn load_readonly_json(state: &Path) -> Vec<Value> {
    let items = load_readonly_in(state);
    let now_epoch = epoch() as i64;
    items
        .iter()
        .map(|w| {
            let mut obj = w.to_json();
            obj["repoLabel"] = json!(w.repo_label());
            obj["focus"] = json!(focus_for_item(w, &items, state, now_epoch));
            obj["next"] = json!(next_action_for(w, &items, state));
            if !w.wait_on.is_empty() {
                obj["waitOnStatus"] = json!(w
                    .wait_on
                    .iter()
                    .map(|c| {
                        let ev = evaluate_condition(c, w, &items, state, now_epoch);
                        json!({
                            "condition": ev.raw,
                            "satisfied": ev.satisfied,
                            "detail": ev.detail,
                            "pointer": ev.pointer,
                        })
                    })
                    .collect::<Vec<_>>());
            }
            if !w.verify_on.is_empty() {
                obj["verifyOnStatus"] = json!(w
                    .verify_on
                    .iter()
                    .map(|c| {
                        let ev = evaluate_condition(c, w, &items, state, now_epoch);
                        json!({
                            "condition": ev.raw,
                            "satisfied": ev.satisfied,
                            "detail": ev.detail,
                            "pointer": ev.pointer,
                        })
                    })
                    .collect::<Vec<_>>());
            }
            obj
        })
        .collect()
}

pub fn load_raw_readonly(state: &Path) -> Vec<WorkItem> {
    load_raw(state)
}

pub fn load_readonly_in(state: &Path) -> Vec<WorkItem> {
    load_readonly_in_at(state, epoch() as i64)
}

pub fn load_readonly_in_at(state: &Path, now_epoch: i64) -> Vec<WorkItem> {
    let mut items = load_raw(state);
    if needs_legacy_migration(state) {
        let _ = migrate_legacy_impl(state, &mut items, false);
    }
    let _ = reconcile_all_locked_full_at(state, &mut items, None, None, false, now_epoch);
    let _ = crate::owner_drop::apply_readonly_overlay(state, &mut items, None);
    items
}

pub(super) fn load_synced_in(state: &Path) -> Res<Vec<WorkItem>> {
    // Fast lock-free path: if no legacy migration is pending and no state changed,
    // return the atomically-written snapshot directly without touching `.state.lock`.
    let needs_mig = needs_legacy_migration(state);
    let mut snapshot = load_raw(state);
    let prefetch = prefetch_reconcile_conditions(state, &snapshot, &[]);
    let preview = reconcile_all_locked_with_prefetch(state, &mut snapshot, None, Some(&prefetch));
    let drop_needs = crate::owner_drop::needs_sync_readonly(state, &snapshot, None);
    if !needs_mig && !preview.changed && preview.to_fill_dispatch.is_empty() && !drop_needs {
        let _ = crate::owner_drop::apply_readonly_overlay(state, &mut snapshot, None);
        return Ok(snapshot);
    }

    fs::create_dir_all(state).map_err(|e| format!("{}: {e}", state.display()))?;
    let guard = crate::locks::acquire_state(state).map_err(|e| e.to_string())?;
    let (items, outcome) = {
        let _guard = guard;
        let mut items = load_raw(state);
        let mig = migrate_legacy_locked(state, &mut items);
        let drop_res = crate::owner_drop::sync_locked(state, &mut items, None);
        let outcome = reconcile_all_locked_with_prefetch(state, &mut items, None, Some(&prefetch));
        if mig || drop_res.work_changed || outcome.changed {
            save_raw(state, &items)?;
        }
        (items, outcome)
    };
    let dispatched = emit_reconcile_events_and_dispatch(state, &outcome);
    if !dispatched.is_empty() {
        return Ok(load_raw(state));
    }
    Ok(items)
}

/// Opportunistic zero-token stale/expiry check (called ONLY from write paths and background workers,
/// never from read paths like `status` / `work` / `snapshot` / TUI).
pub fn check_stale_and_expired() {
    let state = state_dir();
    let has_work = work_path(&state).is_file();
    if !has_work {
        if !crate::owner_drop::needs_sync_readonly(&state, &[], None) {
            return;
        }
        let _ = fs::create_dir_all(&state);
        let Ok(_guard) = crate::locks::try_acquire_state(&state) else {
            return;
        };
        let mut items = load_raw(&state);
        let drop_res = crate::owner_drop::sync_locked(&state, &mut items, None);
        if drop_res.work_changed {
            let _ = save_raw(&state, &items);
        }
        return;
    }
    let mut snapshot = load_raw(&state);
    let prefetch = prefetch_reconcile_conditions(&state, &snapshot, &[]);
    let preview = reconcile_all_locked_with_prefetch(&state, &mut snapshot, None, Some(&prefetch));
    let drop_needs = crate::owner_drop::needs_sync_readonly(&state, &snapshot, None);
    if !preview.changed && preview.to_fill_dispatch.is_empty() && !drop_needs {
        return;
    }
    let Ok(_guard) = crate::locks::try_acquire_state(&state) else {
        return;
    };
    let outcome = {
        let mut items = load_raw(&state);
        let mig = migrate_legacy_locked(&state, &mut items);
        let drop_res = crate::owner_drop::sync_locked(&state, &mut items, None);
        let outcome =
            reconcile_all_locked_with_prefetch(&state, &mut items, None, Some(&prefetch));
        if mig || drop_res.work_changed || outcome.changed {
            let _ = save_raw(&state, &items);
        }
        outcome
    };
    drop(_guard);
    let _ = emit_reconcile_events_and_dispatch(&state, &outcome);
}

