use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OwnerStatus {
    Waiting,
    Resolved,
    Rejected,
    MissingFile,
}

/// Strictly read-only scan of `<repo>/docs/owner/README.md` for `owner_ref` (e.g. `Q18` or `D002`).
/// NEVER writes to or modifies `docs/owner/README.md`.
pub fn check_owner_readme(repo: &Path, owner_ref: &str) -> OwnerStatus {
    let path = repo.join("docs/owner/README.md");
    let Ok(content) = fs::read_to_string(&path) else {
        return OwnerStatus::MissingFile;
    };
    let needle = owner_ref.trim();
    if needle.is_empty() {
        return OwnerStatus::Resolved;
    }
    let mut in_rejected = false;
    let mut in_footer = false;
    let mut found_open = false;
    let mut found_rejected = false;

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed == "---" {
            in_footer = true;
            continue;
        }
        if in_footer {
            continue;
        }
        if trimmed.starts_with("## ") {
            in_rejected = trimmed.contains("已否");
            continue;
        }
        if !trimmed.starts_with('|') {
            continue;
        }
        if contains_owner_token(trimmed, needle) {
            if in_rejected {
                found_rejected = true;
            } else {
                found_open = true;
            }
        }
    }
    if found_open {
        OwnerStatus::Waiting
    } else if found_rejected {
        OwnerStatus::Rejected
    } else {
        OwnerStatus::Resolved
    }
}

fn contains_owner_token(line: &str, token: &str) -> bool {
    let bytes = line.as_bytes();
    let tbytes = token.as_bytes();
    if tbytes.is_empty() || bytes.len() < tbytes.len() {
        return false;
    }
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut start = 0;
    while let Some(pos) = line[start..].find(token) {
        let abs = start + pos;
        let before_ok = abs == 0 || !is_word(bytes[abs - 1]);
        let after = abs + tbytes.len();
        let after_ok = after >= bytes.len() || !is_word(bytes[after]);
        if before_ok && after_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

#[derive(Clone, Debug)]
pub struct CondEval {
    pub raw: String,
    pub satisfied: bool,
    pub detail: String,
    pub pointer: String,
}

fn resolve_git_common_dir_fs(repo: &Path) -> Option<PathBuf> {
    if !repo.is_dir() {
        return None;
    }
    if repo.join("HEAD").is_file() && repo.join("objects").is_dir() {
        return Some(repo.to_path_buf());
    }
    let dot_git = repo.join(".git");
    if dot_git.is_dir() {
        return Some(dot_git);
    }
    if dot_git.is_file() {
        let content = fs::read_to_string(&dot_git).ok()?;
        let raw = content.trim().strip_prefix("gitdir:")?.trim();
        let gitdir = {
            let p = PathBuf::from(raw);
            if p.is_absolute() {
                p
            } else {
                repo.join(p)
            }
        };
        if let Ok(common_raw) = fs::read_to_string(gitdir.join("commondir")) {
            let trimmed = common_raw.trim();
            if !trimmed.is_empty() {
                let cp = PathBuf::from(trimmed);
                let resolved = if cp.is_absolute() {
                    cp
                } else {
                    gitdir.join(cp)
                };
                if resolved.is_dir() {
                    return Some(resolved);
                }
            }
        }
        if gitdir.is_dir() {
            return Some(gitdir);
        }
    }
    None
}

fn git_object_dirs_fs(git_dir: &Path) -> Vec<PathBuf> {
    let main = git_dir.join("objects");
    let mut dirs = vec![main.clone()];
    let mut seen: HashSet<PathBuf> = HashSet::new();
    seen.insert(main);
    let mut idx = 0;
    while idx < dirs.len() {
        let alts = dirs[idx].join("info/alternates");
        idx += 1;
        for line in read(&alts).lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let p = PathBuf::from(line);
            let p = if p.is_absolute() {
                p
            } else {
                dirs[idx - 1].join(p)
            };
            if p.is_dir() && seen.insert(p.clone()) {
                dirs.push(p);
            }
        }
    }
    dirs
}

fn entry_matches_hex_prefix(entry: &[u8], full_bytes: &[u8], odd_nibble: Option<u8>) -> bool {
    if entry.len() < full_bytes.len() {
        return false;
    }
    if &entry[..full_bytes.len()] != full_bytes {
        return false;
    }
    if let Some(nib) = odd_nibble {
        if entry.len() <= full_bytes.len() || (entry[full_bytes.len()] >> 4) != nib {
            return false;
        }
    }
    true
}

fn sha_prefix_exists_fs(obj_dirs: &[PathBuf], sha_lower: &str) -> Option<bool> {
    if sha_lower.len() < 4
        || sha_lower.len() > 40
        || !sha_lower.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Some(false);
    }
    let prefix = &sha_lower[..2];
    let suffix = &sha_lower[2..];
    let b0 = u8::from_str_radix(prefix, 16).ok()? as usize;

    let mut full_bytes = Vec::with_capacity(sha_lower.len() / 2);
    let bytes = sha_lower.as_bytes();
    for pair in bytes.chunks_exact(2) {
        let hi = (pair[0] as char).to_digit(16)? as u8;
        let lo = (pair[1] as char).to_digit(16)? as u8;
        full_bytes.push((hi << 4) | lo);
    }
    let odd_nibble = if sha_lower.len() % 2 == 1 {
        Some((bytes[sha_lower.len() - 1] as char).to_digit(16)? as u8)
    } else {
        None
    };

    let mut unknown = false;
    for dir in obj_dirs {
        let loose_dir = dir.join(prefix);
        if sha_lower.len() == 40 {
            if loose_dir.join(suffix).is_file() {
                return Some(true);
            }
        } else if let Ok(entries) = fs::read_dir(&loose_dir) {
            for ent in entries.flatten() {
                let name = ent.file_name();
                if let Some(ns) = name.to_str() {
                    if ns.starts_with(suffix) && ent.path().is_file() {
                        return Some(true);
                    }
                }
            }
        }

        let pack_dir = dir.join("pack");
        let Ok(entries) = fs::read_dir(&pack_dir) else {
            continue;
        };
        for ent in entries.flatten() {
            let path = ent.path();
            if path.extension().and_then(|e| e.to_str()) != Some("idx") {
                continue;
            }
            let Ok(data) = fs::read(&path) else {
                unknown = true;
                continue;
            };
            if data.len() < 1032 || &data[0..8] != b"\xfftOc\x00\x00\x00\x02" {
                unknown = true;
                continue;
            }
            let u32_at = |offset: usize| -> usize {
                u32::from_be_bytes([
                    data[offset],
                    data[offset + 1],
                    data[offset + 2],
                    data[offset + 3],
                ]) as usize
            };
            let mut lo = if b0 == 0 { 0 } else { u32_at(8 + (b0 - 1) * 4) };
            let mut hi = u32_at(8 + b0 * 4);
            let total = u32_at(8 + 255 * 4);
            let table_end = 1032usize.saturating_add(total.saturating_mul(20));
            if lo > hi || hi > total || data.len() < table_end {
                unknown = true;
                continue;
            }
            // Binary search for lower bound of full_bytes prefix within [lo, hi)
            let orig_hi = hi;
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let off = 1032 + mid * 20;
                if &data[off..off + full_bytes.len()] < full_bytes.as_slice() {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            let mut scan = lo;
            while scan < orig_hi {
                let off = 1032 + scan * 20;
                let entry = &data[off..off + 20];
                if &entry[..full_bytes.len()] != full_bytes.as_slice() {
                    break;
                }
                if entry_matches_hex_prefix(entry, &full_bytes, odd_nibble) {
                    return Some(true);
                }
                scan += 1;
            }
        }
    }
    if unknown { None } else { Some(false) }
}

pub fn commit_exists_in_repo(repo: &Path, sha: &str) -> bool {
    let sha_lower = sha.trim().to_ascii_lowercase();
    if sha_lower.len() < 4
        || sha_lower.len() > 40
        || !sha_lower.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return false;
    }
    let Some(git_dir) = resolve_git_common_dir_fs(repo) else {
        return false;
    };
    let obj_dirs = git_object_dirs_fs(&git_dir);
    match sha_prefix_exists_fs(&obj_dirs, &sha_lower) {
        Some(found) => found,
        None if crate::locks::holding_state_lock() => false,
        None => Command::new("git")
            .arg("--git-dir")
            .arg(&git_dir)
            .args(["cat-file", "-e", &format!("{sha_lower}^{{commit}}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|st| st.success()),
    }
}

#[derive(Default)]
pub(super) struct ReconcilePrefetch {
    /// Precomputed `is_run_applied(run_ref, state, repo_hint)` keyed by `(repo, run_ref)`.
    pub(super) run_applied: HashMap<(String, String), bool>,
    /// Precomputed `commit_exists_in_repo(repo, sha)` keyed by `(repo, sha)`.
    pub(super) commit_exists: HashMap<(String, String), bool>,
}

/// Precompute potentially slow git/worktree-backed condition checks (`run_applied:*`,
/// `commit_exists:*`) strictly OUTSIDE `state/.state.lock` (P8: lock holds only state I/O).
pub(super) fn prefetch_reconcile_conditions(
    state: &Path,
    items: &[WorkItem],
    extra: &[(&str, &str)],
) -> ReconcilePrefetch {
    let mut out = ReconcilePrefetch::default();
    let mut record = |repo: &str, cond: &str| {
        if let Some(run_ref) = cond.strip_prefix("run_applied:") {
            let key = (repo.to_string(), run_ref.to_string());
            out.run_applied.entry(key).or_insert_with(|| {
                let hint = (!repo.is_empty()).then_some(repo);
                is_run_applied(run_ref, state, hint)
            });
        } else if let Some(wid) = cond.strip_prefix("work_applied:") {
            let norm = normalize_work_id(wid).unwrap_or_else(|| wid.to_string());
            if let Some(target) = items.iter().find(|w| w.id == norm) {
                let eff_repo = if !repo.is_empty() {
                    repo
                } else {
                    target.repo.as_str()
                };
                let hint = (!eff_repo.is_empty()).then_some(eff_repo);
                if let Some(target_run) = replied_auto_close_target(target) {
                    let key = (repo.to_string(), target_run.clone());
                    out.run_applied
                        .entry(key)
                        .or_insert_with(|| is_run_applied(&target_run, state, hint));
                } else if target.applied {
                    if let Some(latest_rid) = target.latest_run_id() {
                        let key = (repo.to_string(), latest_rid.to_string());
                        out.run_applied
                            .entry(key)
                            .or_insert_with(|| is_run_applied(latest_rid, state, hint));
                    }
                }
            }
        } else if let Some(sha_raw) = cond.strip_prefix("commit_exists:") {
            let sha = sha_raw.trim();
            if !sha.is_empty() {
                let repo_str = if repo.is_empty() {
                    current_repo_str()
                } else {
                    repo.to_string()
                };
                let key = (repo_str.clone(), sha.to_string());
                out.commit_exists
                    .entry(key)
                    .or_insert_with(|| commit_exists_in_repo(Path::new(&repo_str), sha));
            }
        }
    };
    for item in items {
        if item.state == "done" {
            continue;
        }
        for c in &item.wait_on {
            record(&item.repo, c);
        }
        for c in &item.verify_on {
            record(&item.repo, c);
        }
    }
    for (repo, cond) in extra {
        record(repo, cond);
    }
    out
}

pub(super) fn prefetch_reconcile_for_state(state: &Path, extra: &[(&str, &str)]) -> ReconcilePrefetch {
    let items = load_raw(state);
    prefetch_reconcile_conditions(state, &items, extra)
}

pub fn evaluate_condition(
    cond: &str,
    item: &WorkItem,
    all_items: &[WorkItem],
    state: &Path,
    now_epoch: i64,
) -> CondEval {
    evaluate_condition_with_prefetch(cond, item, all_items, state, now_epoch, None)
}

/// Resolve a run reference (run ID or slug) to a human-readable display name
/// by checking `<runs_dir>/<run_ref>/meta.json` across registered repos, falling
/// back to stripping a leading `YYYYMMDD-HHMMSS-` timestamp prefix.
pub(crate) fn resolve_run_display_name(
    run_ref: &str,
    state: &Path,
    preferred_repo: Option<&str>,
) -> String {
    let trimmed = run_ref.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let try_dir = |rdir: &Path| -> Option<String> {
        let meta = json(rdir.join("meta.json"));
        let raw_name = s(&meta, "name");
        if raw_name.is_empty() {
            return None;
        }
        let cleaned = notes::strip_reply_prefixes(raw_name).0.trim();
        if cleaned.is_empty() {
            Some(raw_name.to_string())
        } else {
            Some(cleaned.to_string())
        }
    };
    if let Some(repo) = preferred_repo {
        if !repo.is_empty() {
            let direct = Path::new(repo).join(".local/run/delegate").join(trimmed);
            if direct.join("meta.json").is_file() {
                if let Some(nm) = try_dir(&direct) {
                    return nm;
                }
            }
        }
    }
    for (_, runs_dir) in registered_repo_runs(state) {
        let direct = runs_dir.join(trimmed);
        if direct.join("meta.json").is_file() {
            if let Some(nm) = try_dir(&direct) {
                return nm;
            }
        }
    }
    // Fallback: strip leading YYYYMMDD-HHMMSS- if present
    let b = trimmed.as_bytes();
    if b.len() > 16
        && b[0..8].iter().all(|c| c.is_ascii_digit())
        && b[8] == b'-'
        && b[9..15].iter().all(|c| c.is_ascii_digit())
        && b[15] == b'-'
    {
        return trimmed[16..].to_string();
    }
    trimmed.to_string()
}

pub(super) fn evaluate_condition_with_prefetch(
    cond: &str,
    item: &WorkItem,
    all_items: &[WorkItem],
    state: &Path,
    now_epoch: i64,
    prefetch: Option<&ReconcilePrefetch>,
) -> CondEval {
    if let Some(run_ref) = cond.strip_prefix("run_applied:") {
        let ok = prefetch
            .and_then(|p| {
                p.run_applied
                    .get(&(item.repo.clone(), run_ref.to_string()))
                    .copied()
            })
            .unwrap_or_else(|| is_run_applied(run_ref, state, Some(&item.repo)));
        let disp = resolve_run_display_name(run_ref, state, Some(&item.repo));
        return CondEval {
            raw: cond.to_string(),
            satisfied: ok,
            detail: if ok {
                format!("上游 {disp} 已合入")
            } else {
                format!("等 {disp} 合入")
            },
            pointer: format!("delegate show {run_ref}"),
        };
    }
    if let Some(run_ref) = cond.strip_prefix("run_delivered:") {
        let ok = is_run_delivered(run_ref, state, Some(&item.repo));
        let disp = resolve_run_display_name(run_ref, state, Some(&item.repo));
        return CondEval {
            raw: cond.to_string(),
            satisfied: ok,
            detail: if ok {
                format!("上游 {disp} 已交付")
            } else {
                format!("等 {disp} 交付")
            },
            pointer: format!("delegate show {run_ref}"),
        };
    }
    if let Some(wid) = cond.strip_prefix("work_applied:") {
        let norm = normalize_work_id(wid).unwrap_or_else(|| wid.to_string());
        let target = all_items.iter().find(|w| w.id == norm);
        let lookup_run_applied = |run_ref: &str, repo_hint: &str| -> bool {
            prefetch
                .and_then(|p| {
                    p.run_applied
                        .get(&(item.repo.clone(), run_ref.to_string()))
                        .or_else(|| p.run_applied.get(&(repo_hint.to_string(), run_ref.to_string())))
                        .copied()
                })
                .unwrap_or_else(|| {
                    let hint = if !item.repo.is_empty() {
                        Some(item.repo.as_str())
                    } else if !repo_hint.is_empty() {
                        Some(repo_hint)
                    } else {
                        None
                    };
                    is_run_applied(run_ref, state, hint)
                })
        };
        let (ok, detail) = match target {
            Some(w) if w.state == "done" && w.closed_kind == "dropped" => {
                (false, format!("工作项 {norm} 已放弃（需人工确认）"))
            }
            Some(w) if replied_auto_close_target(w).is_some() => {
                let target_run = replied_auto_close_target(w).unwrap();
                let applied_now = lookup_run_applied(&target_run, &w.repo);
                if applied_now {
                    (true, format!("工作项 {norm} 续作已合入"))
                } else {
                    let repo_hint = if !item.repo.is_empty() {
                        Some(item.repo.as_str())
                    } else if !w.repo.is_empty() {
                        Some(w.repo.as_str())
                    } else {
                        None
                    };
                    let disp = resolve_run_display_name(&target_run, state, repo_hint);
                    (false, format!("等 {norm} 续作 {disp} 合入"))
                }
            }
            Some(w) if w.applied => {
                let repo_hint = if !item.repo.is_empty() {
                    Some(item.repo.as_str())
                } else if !w.repo.is_empty() {
                    Some(w.repo.as_str())
                } else {
                    None
                };
                let replied_followup = w.latest_run_id().filter(|latest_rid| {
                    match resolve_reply_chain_tail(latest_rid, state, repo_hint) {
                        ChainTailResolution::Live { walked_reply, .. } => walked_reply,
                        ChainTailResolution::NonLive {
                            walked_reply,
                            superseded_unknown_child,
                            ..
                        } => walked_reply || superseded_unknown_child,
                    }
                });
                if let Some(latest_rid) = replied_followup {
                    let applied_now = lookup_run_applied(latest_rid, &w.repo);
                    if applied_now {
                        (true, format!("工作项 {norm} 续作已合入"))
                    } else {
                        let disp = resolve_run_display_name(latest_rid, state, repo_hint);
                        (false, format!("等 {norm} 续作 {disp} 合入"))
                    }
                } else {
                    (true, format!("工作项 {norm} 已合入"))
                }
            }
            Some(w) if w.state == "done" => (true, format!("工作项 {norm} 已关闭")),
            Some(w) => (false, format!("等 {norm} 合入（当前 {}）", w.state)),
            None => (false, format!("找不到工作项 {norm}")),
        };
        return CondEval {
            raw: cond.to_string(),
            satisfied: ok,
            detail,
            pointer: format!("delegate work show {norm}"),
        };
    }
    if let Some(wid) = cond.strip_prefix("work_closed:") {
        let norm = normalize_work_id(wid).unwrap_or_else(|| wid.to_string());
        let target = all_items.iter().find(|w| w.id == norm);
        let (ok, detail) = match target {
            Some(w) if w.state == "done" && w.closed_kind != "dropped" => {
                (true, format!("工作项 {norm} 已关闭"))
            }
            Some(w) if w.state == "done" && w.closed_kind == "dropped" => {
                (false, format!("工作项 {norm} 已放弃（需人工确认）"))
            }
            Some(w) => (false, format!("等 {norm} 关闭（当前 {}）", w.state)),
            None => (false, format!("找不到工作项 {norm}")),
        };
        return CondEval {
            raw: cond.to_string(),
            satisfied: ok,
            detail,
            pointer: format!("delegate work show {norm}"),
        };
    }
    if let Some(oref) = cond.strip_prefix("owner:") {
        let trimmed = oref.trim();
        let norm = normalize_work_id(trimmed).unwrap_or_else(|| trimmed.to_string());
        if let Some(owner_item) = all_items
            .iter()
            .find(|w| w.id == norm || w.id.eq_ignore_ascii_case(trimmed))
        {
            let (ok, detail) = if owner_item.state == "done" && owner_item.closed_kind != "dropped" {
                if owner_item.close_evidence.is_empty() {
                    (true, format!("所有者 {} 已定", owner_item.id))
                } else {
                    (
                        true,
                        format!(
                            "所有者 {} 已定：{}",
                            owner_item.id,
                            clip_chars(&owner_item.close_evidence, 22)
                        ),
                    )
                }
            } else if owner_item.state == "done" && owner_item.closed_kind == "dropped" {
                (false, format!("所有者 {} 已否（需人工确认）", owner_item.id))
            } else {
                (false, format!("等所有者 {}", owner_item.id))
            };
            return CondEval {
                raw: cond.to_string(),
                satisfied: ok,
                detail,
                pointer: format!("delegate work show {}", owner_item.id),
            };
        }
        let repo_path = if item.repo.is_empty() {
            PathBuf::from(current_repo_str())
        } else {
            PathBuf::from(&item.repo)
        };
        let readme = repo_path.join("docs/owner/README.md");
        let (ok, detail) = match check_owner_readme(&repo_path, oref) {
            OwnerStatus::Waiting => (false, format!("等所有者 {oref}")),
            OwnerStatus::Resolved => (true, format!("所有者 {oref} 已拍板/移出案头")),
            OwnerStatus::Rejected => (true, format!("所有者 {oref} 已否")),
            OwnerStatus::MissingFile => (false, format!("等所有者 {oref}（未找到工作项或 docs/owner/README.md）")),
        };
        return CondEval {
            raw: cond.to_string(),
            satisfied: ok,
            detail,
            pointer: readme.to_string_lossy().into_owned(),
        };
    }
    if let Some(text) = cond.strip_prefix("human:") {
        let t = text.trim();
        return CondEval {
            raw: cond.to_string(),
            satisfied: false,
            detail: format!("待人工确认：{t}"),
            pointer: format!("delegate work close {} --evidence \"…\"", item.id),
        };
    }
    if let Some(sha_raw) = cond.strip_prefix("commit_exists:") {
        let sha = sha_raw.trim();
        let repo_str = if item.repo.is_empty() {
            current_repo_str()
        } else {
            item.repo.clone()
        };
        let repo_path = PathBuf::from(&repo_str);
        let ok = !sha.is_empty()
            && prefetch
                .and_then(|p| {
                    p.commit_exists
                        .get(&(repo_str.clone(), sha.to_string()))
                        .copied()
                })
                .unwrap_or_else(|| commit_exists_in_repo(&repo_path, sha));
        return CondEval {
            raw: cond.to_string(),
            satisfied: ok,
            detail: if ok {
                format!("提交 {sha} 已存在")
            } else {
                format!("等提交 {sha}")
            },
            pointer: if repo_path.as_os_str().is_empty() {
                format!("git show --stat {sha}")
            } else {
                format!("git -C {} show --stat {sha}", repo_path.display())
            },
        };
    }
    if let Some(ts_str) = cond.strip_prefix("after_time:") {
        let parsed = parse_iso_or_date_epoch(ts_str);
        let ok = parsed.is_some_and(|t| now_epoch >= t);
        let local_t = parsed
            .map(|t| crate::eta::format_local_short(t, now_epoch))
            .unwrap_or_else(|| ts_str.to_string());
        return CondEval {
            raw: cond.to_string(),
            satisfied: ok,
            detail: if ok {
                format!("已到时间 {local_t}")
            } else {
                format!("等到 {local_t}")
            },
            pointer: String::new(),
        };
    }
    CondEval {
        raw: cond.to_string(),
        satisfied: false,
        detail: format!("未知前置：{cond}"),
        pointer: String::new(),
    }
}

pub(super) fn latest_live_run_excluding(
    item: &WorkItem,
    state: &Path,
    exclude_run: Option<&str>,
) -> Option<(String, PathBuf)> {
    for rid in item.runs.iter().rev() {
        if exclude_run.is_some_and(|ex| ex == rid.as_str()) {
            continue;
        }
        if let Some(dir) = find_live_run_dir(rid, &item.run_dirs, state) {
            return Some((rid.clone(), dir));
        }
    }
    None
}

pub(super) fn latest_live_run(item: &WorkItem, state: &Path) -> Option<(String, PathBuf)> {
    latest_live_run_excluding(item, state, None)
}

