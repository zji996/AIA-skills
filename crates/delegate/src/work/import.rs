use super::*;

// ---------------------------------------------------------------------------
// `delegate work import-md <file> [--dry-run]`
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub(super) struct ImportedDraft {
    pub(super) line_no: usize,
    pub(super) section: String,
    pub(super) raw_text: String,
    pub(super) title: String,
    pub(super) state: String,
    pub(super) wait_on: Vec<String>,
    pub(super) brief: String,
    pub(super) owner_ref: String,
    pub(super) done_when: String,
    pub(super) suspected_stale: Option<String>,
    pub(super) duplicate_of: Option<String>,
}

impl ImportedDraft {
    pub(super) fn to_json(&self, file_str: &str) -> Value {
        let mut obj = json!({
            "source": format!("{file_str}:{}", self.line_no),
            "section": self.section,
            "title": self.title,
            "state": self.state,
            "waitOn": self.wait_on,
            "raw": self.raw_text,
        });
        if !self.brief.is_empty() {
            obj["brief"] = json!(self.brief);
        }
        if !self.owner_ref.is_empty() {
            obj["ownerRef"] = json!(self.owner_ref);
        }
        if !self.done_when.is_empty() {
            obj["doneWhen"] = json!(self.done_when);
        }
        if let Some(stale) = &self.suspected_stale {
            obj["suspectedStale"] = json!(stale);
        }
        if let Some(dup) = &self.duplicate_of {
            obj["duplicateOf"] = json!(dup);
        }
        obj
    }
}

fn extract_brief_path(text: &str) -> String {
    for token in text.split(|c: char| {
        c.is_whitespace() || "（）()[]【】、，,;；\"'`：:".contains(c)
    }) {
        if (token.contains(".local/plan/") || token.starts_with("brief-")) && token.ends_with(".md")
        {
            return token.to_string();
        }
    }
    String::new()
}

fn extract_hex_run_ref(text: &str) -> Option<String> {
    // Match 4-8 char hex run suffix mentioned near 合入/交付/链 (e.g. `007d`, `83cb`)
    for raw in text.split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_') {
        let tok = raw.trim();
        if tok.len() >= 4
            && tok.len() <= 8
            && tok.bytes().all(|b| b.is_ascii_hexdigit())
            && tok.bytes().any(|b| b.is_ascii_digit())
            && tok.bytes().any(|b| matches!(b, b'a'..=b'f' | b'A'..=b'F'))
        {
            return Some(tok.to_lowercase());
        }
    }
    None
}

fn extract_owner_ref(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + 2 <= bytes.len() {
        let ch = bytes[i];
        if matches!(ch, b'Q' | b'D') && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric()) {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            let digits = j - (i + 1);
            let after_ok = j >= bytes.len() || !bytes[j].is_ascii_alphanumeric();
            if (1..=4).contains(&digits) && after_ok {
                return Some(text[i..j].to_string());
            }
        }
        i += 1;
    }
    None
}

fn extract_future_mmdd(text: &str, current_year: i32, now_epoch: i64) -> Option<String> {
    let bytes = text.as_bytes();
    let mut best: Option<(i64, String)> = None;
    let mut i = 0;
    while i + 5 <= bytes.len() {
        let before_ok = i == 0 || !bytes[i - 1].is_ascii_digit();
        let after_ok = i + 5 >= bytes.len() || !bytes[i + 5].is_ascii_digit();
        if before_ok
            && after_ok
            && bytes[i].is_ascii_digit()
            && bytes[i + 1].is_ascii_digit()
            && bytes[i + 2] == b'-'
            && bytes[i + 3].is_ascii_digit()
            && bytes[i + 4].is_ascii_digit()
        {
            let m: i32 = text[i..i + 2].parse().unwrap_or(0);
            let d: i32 = text[i + 3..i + 5].parse().unwrap_or(0);
            if (1..=12).contains(&m) && (1..=31).contains(&d) {
                let iso_str = format!("{current_year:04}-{m:02}-{d:02}T00:00:00Z");
                if let Some(ts) = iso_epoch(&iso_str) {
                    if ts > now_epoch && best.as_ref().is_none_or(|(b_ts, _)| ts < *b_ts) {
                        best = Some((ts, iso_str));
                    }
                }
            }
        }
        i += 1;
    }
    best.map(|(_, s)| s)
}

fn extract_title_from_bullet(text: &str) -> String {
    let split = text
        .split(['：', '。', '；'])
        .next()
        .unwrap_or(text)
        .trim();
    clip_chars(if split.is_empty() { text } else { split }, 36)
}

pub(super) fn tokenize_for_match(text: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            cur.push(ch.to_ascii_lowercase());
        } else {
            if cur.len() >= 3 {
                out.insert(cur.clone());
            }
            cur.clear();
        }
    }
    if cur.len() >= 3 {
        out.insert(cur);
    }
    // CJK bigrams
    let cjk: Vec<char> = text
        .chars()
        .filter(|c| ('\u{4E00}'..='\u{9FFF}').contains(c))
        .collect();
    for win in cjk.windows(2) {
        out.insert(format!("{}{}", win[0], win[1]));
    }
    out
}

fn load_applied_history_records(state: &Path, extra_repo: Option<&str>) -> Vec<Value> {
    let mut out = Vec::new();
    let mut seen_runs = HashSet::new();
    for path in history_files_for_state(state, extra_repo) {
        let Ok(f) = OpenOptions::new().read(true).open(&path) else {
            continue;
        };
        for line in BufReader::new(f).lines().map_while(Result::ok) {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            if s(&v, "appliedAt").is_empty() {
                continue;
            }
            let rid = s(&v, "run").to_string();
            if !rid.is_empty() && seen_runs.insert(rid) {
                out.push(v);
            }
        }
    }
    out
}

fn parse_backlog_list_item(trimmed: &str) -> Option<&str> {
    let rest = if let Some(r) = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .or_else(|| trimmed.strip_prefix("+ "))
    {
        r.trim()
    } else {
        let idx = trimmed.find(['.', ')'])?;
        if idx > 0
            && idx <= 4
            && trimmed[..idx].bytes().all(|b| b.is_ascii_digit())
            && trimmed[idx + 1..].starts_with(char::is_whitespace)
        {
            trimmed[idx + 1..].trim()
        } else {
            return None;
        }
    };

    // Handle Markdown task checkboxes: skip completed `- [x]` / `- [X]`, strip unchecked `- [ ]`.
    if let Some(after_done) = rest
        .strip_prefix("[x]")
        .or_else(|| rest.strip_prefix("[X]"))
    {
        if after_done.is_empty() || after_done.starts_with(char::is_whitespace) {
            return None;
        }
    }
    let text = if let Some(after_open) = rest.strip_prefix("[ ]") {
        after_open.trim()
    } else {
        rest
    };
    (!text.is_empty()).then_some(text)
}

pub(super) fn parse_markdown_backlog(
    file: &Path,
    state: &Path,
    repo_hint: Option<&str>,
    existing_items: &[WorkItem],
) -> Res<Vec<ImportedDraft>> {
    let content = fs::read_to_string(file).map_err(|e| format!("{}: {e}", file.display()))?;
    let now_epoch = epoch() as i64;
    let current_year = format_epoch(now_epoch, false, "%Y")
        .parse::<i32>()
        .unwrap_or(2026);
    let hist = load_applied_history_records(state, repo_hint);
    let hist_tokens: Vec<(String, String, HashSet<String>)> = hist
        .iter()
        .map(|h| {
            let rid = s(h, "run").to_string();
            let applied_at = s(h, "appliedAt").to_string();
            let combined = format!(
                "{} {} {}",
                s(h, "name"),
                s(h, "promptFirstLine"),
                s(h, "conclusion")
            );
            (rid, applied_at, tokenize_for_match(&combined))
        })
        .collect();

    let mut h2_section = String::new();
    let mut section = String::new();
    let mut in_fence = false;
    let mut drafts = Vec::new();

    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw_line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if let Some(heading) = trimmed.strip_prefix("### ") {
            let sub = heading.trim();
            section = if h2_section.is_empty() {
                sub.to_string()
            } else {
                format!("{h2_section} / {sub}")
            };
            continue;
        }
        if let Some(heading) = trimmed.strip_prefix("## ") {
            h2_section = heading.trim().to_string();
            section = h2_section.clone();
            continue;
        }
        let Some(text) = parse_backlog_list_item(trimmed) else {
            continue;
        };

        let brief = extract_brief_path(text);
        let owner_ref = if section.contains("所有者") || section.to_ascii_lowercase().contains("owner")
        {
            extract_owner_ref(text).unwrap_or_default()
        } else {
            String::new()
        };

        let mut wait_on: Vec<String> = Vec::new();
        if !owner_ref.is_empty() {
            wait_on.push(format!("owner:{owner_ref}"));
        }
        if let Some(run_ref) = extract_hex_run_ref(text) {
            if text.contains("合入后") || text.contains("合入") {
                wait_on.push(format!("run_applied:{run_ref}"));
            } else if text.contains("交付") {
                wait_on.push(format!("run_delivered:{run_ref}"));
            }
        }
        if let Some(future_iso) = extract_future_mmdd(text, current_year, now_epoch) {
            wait_on.push(format!("after_time:{future_iso}"));
        }

        let proposed_state = if !wait_on.is_empty() {
            "blocked".to_string()
        } else if section.contains("暂缓") {
            "deferred".to_string()
        } else if section.contains("闭环") || section.contains("验证") {
            "verify".to_string()
        } else {
            "ready".to_string()
        };

        let title = extract_title_from_bullet(text);
        let done_when = if text.chars().count() > 36 {
            clip_chars(text, 160)
        } else {
            String::new()
        };

        // Check suspected stale / already-applied against history.jsonl
        let mut suspected_stale: Option<String> = None;
        let item_tokens = tokenize_for_match(text);
        if item_tokens.len() >= 3 {
            let mut best_match: Option<(f64, usize, String, String)> = None;
            for (rid, applied_at, htoks) in &hist_tokens {
                let shared = item_tokens.intersection(htoks).count();
                if shared >= 3 {
                    let ratio = shared as f64 / item_tokens.len().min(htoks.len()).max(1) as f64;
                    if ratio >= 0.45
                        && best_match
                            .as_ref()
                            .is_none_or(|(br, bs, _, _)| (ratio, shared) > (*br, *bs))
                    {
                        best_match = Some((ratio, shared, rid.clone(), applied_at.clone()));
                    }
                }
            }
            if let Some((_, shared, rid, applied_at)) = best_match {
                let short_at = &applied_at[..applied_at.len().min(10)];
                suspected_stale = Some(format!(
                    "history 命中已合入 {rid}（{short_at}，重合 {shared} 词 · delegate show {rid}）"
                ));
            }
        }
        // Also flag if a `run_applied:<ref>` wait_on is ALREADY applied in history
        if suspected_stale.is_none() {
            for w in &wait_on {
                if let Some(rref) = w.strip_prefix("run_applied:") {
                    if is_run_applied(rref, state, repo_hint) {
                        suspected_stale = Some(format!(
                            "前置 {rref} 已合入，导入后可直接转 ready（delegate show {rref}）"
                        ));
                    }
                }
            }
        }

        // Check duplicates in existing work.jsonl
        let duplicate_of = existing_items
            .iter()
            .find(|w| {
                w.state != "done"
                    && ((!brief.is_empty() && w.brief == brief)
                        || (!owner_ref.is_empty() && w.owner_ref == owner_ref)
                        || w.title == title)
            })
            .map(|w| w.id.clone());

        drafts.push(ImportedDraft {
            line_no,
            section: section.clone(),
            raw_text: text.to_string(),
            title,
            state: proposed_state,
            wait_on,
            brief,
            owner_ref,
            done_when,
            suspected_stale,
            duplicate_of,
        });
    }
    Ok(drafts)
}


pub(super) fn import_md_cmd(args: &[String]) -> Res<i32> {
    let mut file_raw: Option<String> = None;
    let mut dry_run = false;
    let mut include_stale = false;
    let mut repo_override: Option<String> = None;
    let mut json_mode = crate::output::json_enabled();

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let (key, inline) = a
            .split_once('=')
            .map_or((a.as_str(), None), |(k, v)| (k, Some(v)));
        match key {
            "--dry-run" => dry_run = true,
            "--include-stale" => include_stale = true,
            "--json" => json_mode = true,
            "--repo" => {
                repo_override = Some(match inline {
                    Some(v) => v.to_string(),
                    None => {
                        i += 1;
                        args.get(i)
                            .cloned()
                            .ok_or("argument --repo: expected one argument")?
                    }
                });
            }
            other if other.starts_with('-') => {
                return Err(unrecognized_arg(
                    a,
                    &["--dry-run", "--include-stale", "--repo", "--json"],
                    "delegate work import-md <FILE> [--dry-run] [--include-stale] [--repo DIR] [--json]",
                ));
            }
            other => {
                if file_raw.is_none() {
                    file_raw = Some(other.to_string());
                } else {
                    return Err(format!("unexpected positional argument: {other}"));
                }
            }
        }
        i += 1;
    }

    let raw = file_raw.ok_or("usage: delegate work import-md <FILE> [--dry-run] [--repo <DIR>] [--json]")?;
    let file_path = PathBuf::from(&raw);
    if !file_path.is_file() {
        return Err(format!("markdown file does not exist: {raw}"));
    }
    let canon_file = fs::canonicalize(&file_path).unwrap_or(file_path);
    let inferred_repo = repo_override
        .map(|r| {
            let p = PathBuf::from(r);
            fs::canonicalize(&p).unwrap_or(p).to_string_lossy().into_owned()
        })
        .or_else(|| {
            canon_file
                .parent()
                .and_then(git_top)
                .map(|p| fs::canonicalize(&p).unwrap_or(p).to_string_lossy().into_owned())
        })
        .unwrap_or_else(current_repo_str);

    let state = state_dir();
    let existing = load_readonly_in(&state);
    let drafts = parse_markdown_backlog(&canon_file, &state, Some(&inferred_repo), &existing)?;
    let file_str = canon_file.to_string_lossy();

    if dry_run {
        let mut ready_cnt = 0usize;
        let mut blocked_cnt = 0usize;
        let mut owner_cnt = 0usize;
        let mut time_cnt = 0usize;
        let mut stale_cnt = 0usize;
        let mut dup_cnt = 0usize;
        for d in &drafts {
            if d.duplicate_of.is_some() {
                dup_cnt += 1;
            }
            if d.suspected_stale.is_some() {
                stale_cnt += 1;
            }
            if d.state == "ready" {
                ready_cnt += 1;
            } else if d.state == "blocked" {
                blocked_cnt += 1;
                if !d.owner_ref.is_empty() {
                    owner_cnt += 1;
                }
                if d.wait_on.iter().any(|w| w.starts_with("after_time:")) {
                    time_cnt += 1;
                }
            }
        }

        if json_mode {
            for d in &drafts {
                println!("{}", d.to_json(&file_str));
            }
            println!(
                "{}",
                json!({
                    "dryRun": true,
                    "file": file_str,
                    "repo": inferred_repo,
                    "total": drafts.len(),
                    "ready": ready_cnt,
                    "blocked": blocked_cnt,
                    "ownerBlocked": owner_cnt,
                    "timeBlocked": time_cnt,
                    "suspectedStale": stale_cnt,
                    "duplicates": dup_cnt,
                })
            );
            return Ok(0);
        }

        println!(
            "导入预览（dry-run，未写入）：共 {} 条 · 就绪 {} · 等待 {}（含所有者 {} / 定时 {}）· 疑似已过期/已合入 {} · 已存在 {}",
            drafts.len(),
            ready_cnt,
            blocked_cnt,
            owner_cnt,
            time_cnt,
            stale_cnt,
            dup_cnt
        );
        println!("源文件：{}（归属仓库：{}）", file_str, short_repo_name(&inferred_repo));
        for (i, d) in drafts.iter().enumerate() {
            let mut tags = Vec::new();
            if let Some(dup) = &d.duplicate_of {
                tags.push(format!("已存在 {dup}"));
            }
            if let Some(stale) = &d.suspected_stale {
                tags.push(format!("疑似过期：{stale}"));
            }
            if !d.wait_on.is_empty() {
                tags.push(format!("前置={}", d.wait_on.join(",")));
            }
            if !d.brief.is_empty() {
                tags.push(format!("说明={}", d.brief));
            }
            let tag_s = if tags.is_empty() {
                String::new()
            } else {
                format!(" · {}", tags.join(" · "))
            };
            println!(
                "{:2}. [{}] {} · {}（{}:{}）{}",
                i + 1,
                d.state,
                d.title,
                if d.section.is_empty() { "-" } else { d.section.as_str() },
                file_str,
                d.line_no,
                tag_s
            );
        }
        println!(
            "确认写入：delegate work import-md {}（写入后请人工核对再删除原文件）",
            shell_quote(&file_str)
        );
        return Ok(0);
    }

    // Actual import
    fs::create_dir_all(&state).map_err(|e| e.to_string())?;
    let now_iso = iso();
    let mut created_ids = Vec::new();
    let mut skipped = 0usize;

    let import_extra: Vec<(&str, &str)> = drafts
        .iter()
        .flat_map(|d| d.wait_on.iter().map(|c| (inferred_repo.as_str(), c.as_str())))
        .collect();
    let prefetch = prefetch_reconcile_for_state(&state, &import_extra);
    {
        let _guard = crate::locks::acquire_state(&state).map_err(|e| e.to_string())?;
        let mut items = load_raw(&state);
        let _ = migrate_legacy_locked(&state, &mut items);

        for d in &drafts {
            if d.duplicate_of.is_some() || (d.suspected_stale.is_some() && !include_stale) {
                skipped += 1;
                continue;
            }
            let id = next_id_locked(&state, &items);
            let item = WorkItem {
                id: id.clone(),
                title: d.title.clone(),
                repo: inferred_repo.clone(),
                state: d.state.clone(),
                done_when: d.done_when.clone(),
                wait_on: d.wait_on.clone(),
                brief: d.brief.clone(),
                owner_ref: d.owner_ref.clone(),
                created_at: now_iso.clone(),
                updated_at: now_iso.clone(),
                state_since: now_iso.clone(),
                origin: format!("import-md:{}:{}", file_str, d.line_no),
                ..Default::default()
            };
            items.push(item);
            created_ids.push(id);
        }
        let _ = reconcile_all_locked_with_prefetch(&state, &mut items, None, Some(&prefetch));
        save_raw(&state, &items)?;
    }

    if json_mode {
        println!(
            "{}",
            json!({
                "imported": created_ids,
                "skipped": skipped,
                "file": file_str,
            })
        );
    } else {
        println!(
            "已导入 {} 条工作项（跳过 {} 条重复/疑似过期）：{} · 查看：delegate work --all",
            created_ids.len(),
            skipped,
            if created_ids.is_empty() {
                "-".to_string()
            } else {
                created_ids.join(", ")
            }
        );
    }
    Ok(0)
}

// ---------------------------------------------------------------------------
// `delegate work import-dag <FILE> [--dry-run] [--repo <DIR>] [--json]`
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub(super) struct DagImportItem {
    pub(super) key: String,
    pub(super) title: String,
    pub(super) class: String,
    pub(super) brief_raw: String,
    pub(super) brief_resolved: String,
    pub(super) done_when: String,
    pub(super) after: Vec<String>,
    pub(super) files: Vec<String>,
    pub(super) tier: String,
    pub(super) model: String,
    pub(super) thinking: String,
}

impl DagImportItem {
    pub(super) fn start_args(&self) -> Vec<String> {
        let mut args = vec!["--worktree".to_string()];
        if !self.tier.is_empty() {
            args.push("--tier".to_string());
            args.push(self.tier.clone());
        }
        if !self.model.is_empty() {
            args.push("--model".to_string());
            args.push(self.model.clone());
        }
        if !self.thinking.is_empty() {
            args.push("--thinking".to_string());
            args.push(self.thinking.clone());
        }
        args
    }
}

fn resolve_dag_brief_path(raw: &str, repo: &str, base_dir: Option<&Path>) -> Option<PathBuf> {
    let p = PathBuf::from(raw);
    if p.is_absolute() {
        return p.is_file().then(|| fs::canonicalize(&p).unwrap_or(p));
    }
    if p.is_file() {
        return Some(fs::canonicalize(&p).unwrap_or(p));
    }
    if !repo.is_empty() {
        let r = Path::new(repo).join(raw);
        if r.is_file() {
            return Some(fs::canonicalize(&r).unwrap_or(r));
        }
    }
    if let Some(bd) = base_dir {
        let b = bd.join(raw);
        if b.is_file() {
            return Some(fs::canonicalize(&b).unwrap_or(b));
        }
    }
    None
}

pub(super) fn parse_dag_import_json(
    doc: &Value,
    repo: &str,
    base_dir: Option<&Path>,
    existing_ids: &HashSet<String>,
) -> Res<Vec<DagImportItem>> {
    let Some(arr) = doc.as_object().and_then(|o| o.get("items")).and_then(Value::as_array) else {
        return Err("import-dag: JSON must be an object with an \"items\" array".into());
    };
    if arr.is_empty() {
        return Err("import-dag: \"items\" array is empty".into());
    }

    let mut seen_keys: HashSet<String> = HashSet::new();
    let mut parsed: Vec<DagImportItem> = Vec::with_capacity(arr.len());

    for (idx, raw_item) in arr.iter().enumerate() {
        let Some(obj) = raw_item.as_object() else {
            return Err(format!("import-dag: items[{idx}] must be an object"));
        };
        let key = obj
            .get("key")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if key.is_empty() {
            return Err(format!("import-dag: items[{idx}] missing non-empty \"key\""));
        }
        if !seen_keys.insert(key.to_string()) {
            return Err(format!("import-dag: duplicate key '{key}'"));
        }
        let title = obj
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if title.is_empty() {
            return Err(format!("import-dag: item '{key}' missing non-empty \"title\""));
        }
        let class = match obj.get("class") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(raw)) => {
                if raw.trim().is_empty() {
                    String::new()
                } else {
                    validate_work_class(raw)
                        .map_err(|e| format!("import-dag: item '{key}': {e}"))?
                }
            }
            Some(_) => {
                return Err(format!(
                    "import-dag: item '{key}': \"class\" must be a string ({})",
                    WORK_CLASSES.join("|")
                ))
            }
        };
        let brief_raw = obj
            .get("brief")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if brief_raw.is_empty() {
            return Err(format!("import-dag: item '{key}' missing non-empty \"brief\" file path"));
        }
        let Some(brief_path) = resolve_dag_brief_path(brief_raw, repo, base_dir) else {
            return Err(format!(
                "import-dag: item '{key}': brief file does not exist: {brief_raw}"
            ));
        };
        let done_when = match obj.get("doneWhen") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(s)) => s.trim().to_string(),
            Some(_) => {
                return Err(format!(
                    "import-dag: item '{key}': \"doneWhen\" must be a string"
                ))
            }
        };
        let mut after: Vec<String> = Vec::new();
        if let Some(av) = obj.get("after").filter(|v| !v.is_null()) {
            let Some(a_arr) = av.as_array() else {
                return Err(format!(
                    "import-dag: item '{key}': \"after\" must be an array of keys"
                ));
            };
            for dep in a_arr {
                let Some(ds) = dep.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                    return Err(format!(
                        "import-dag: item '{key}': \"after\" must contain non-empty key strings"
                    ));
                };
                if !after.iter().any(|x| x == ds) {
                    after.push(ds.to_string());
                }
            }
        }
        let mut files: Vec<String> = Vec::new();
        if let Some(fv) = obj.get("files").filter(|v| !v.is_null()) {
            let Some(f_arr) = fv.as_array() else {
                return Err(format!(
                    "import-dag: item '{key}': \"files\" must be an array of path prefixes"
                ));
            };
            for f in f_arr {
                let Some(fs_raw) = f.as_str() else {
                    return Err(format!(
                        "import-dag: item '{key}': \"files\" must contain non-empty path strings"
                    ));
                };
                let norm = crate::fill::normalize_rel_path(fs_raw);
                if norm.is_empty() || fs_raw.contains('\0') {
                    return Err(format!(
                        "import-dag: item '{key}': \"files\" contains an empty or invalid path"
                    ));
                }
                if !files.contains(&norm) {
                    files.push(norm);
                }
            }
        }
        let tier = match obj.get("tier") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(t)) => {
                let tt = t.trim();
                if !tt.is_empty() && !crate::agents::ALL_TIERS.contains(&tt) {
                    return Err(format!(
                        "import-dag: item '{key}': invalid tier '{tt}' (expected: scout|review|write)"
                    ));
                }
                tt.to_string()
            }
            Some(_) => return Err(format!("import-dag: item '{key}': \"tier\" must be a string")),
        };
        let model = match obj.get("model") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(m)) => {
                let mm = m.trim();
                if !mm.is_empty() {
                    crate::models::validate_model(mm)
                        .map_err(|e| format!("import-dag: item '{key}': {e}"))?;
                }
                mm.to_string()
            }
            Some(_) => return Err(format!("import-dag: item '{key}': \"model\" must be a string")),
        };
        let thinking = match obj.get("thinking") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(th)) => {
                let tt = th.trim();
                if !tt.is_empty() {
                    crate::models::validate_thinking(tt)
                        .map_err(|e| format!("import-dag: item '{key}': {e}"))?;
                }
                tt.to_string()
            }
            Some(_) => {
                return Err(format!(
                    "import-dag: item '{key}': \"thinking\" must be a string"
                ))
            }
        };

        parsed.push(DagImportItem {
            key: key.to_string(),
            title: title.to_string(),
            class,
            brief_raw: brief_raw.to_string(),
            brief_resolved: brief_path.to_string_lossy().into_owned(),
            done_when,
            after,
            files,
            tier,
            model,
            thinking,
        });
    }

    // Validate every `after` reference exists either in the batch or in existing work items.
    let key_to_idx: HashMap<&str, usize> = parsed
        .iter()
        .enumerate()
        .map(|(i, it)| (it.key.as_str(), i))
        .collect();
    for item in &parsed {
        for dep in &item.after {
            if key_to_idx.contains_key(dep.as_str()) {
                continue;
            }
            if normalize_work_id(dep).is_some_and(|id| existing_ids.contains(&id)) {
                continue;
            }
            return Err(format!(
                "import-dag: item '{}' references unknown dependency '{}'",
                item.key, dep
            ));
        }
    }

    // 3-color DFS cycle detection across batch keys (rejects self-loops and any cycle).
    let mut color = vec![0u8; parsed.len()]; // 0=white, 1=gray, 2=black
    fn dfs_cycle(
        u: usize,
        parsed: &[DagImportItem],
        key_to_idx: &HashMap<&str, usize>,
        color: &mut [u8],
    ) -> Option<String> {
        color[u] = 1;
        for dep in &parsed[u].after {
            if let Some(&v) = key_to_idx.get(dep.as_str()) {
                if color[v] == 1 {
                    return Some(format!("{} -> {}", parsed[u].key, parsed[v].key));
                }
                if color[v] == 0 {
                    if let Some(cyc) = dfs_cycle(v, parsed, key_to_idx, color) {
                        return Some(cyc);
                    }
                }
            }
        }
        color[u] = 2;
        None
    }
    for i in 0..parsed.len() {
        if color[i] == 0 {
            if let Some(cyc) = dfs_cycle(i, &parsed, &key_to_idx, &mut color) {
                return Err(format!("import-dag: dependency cycle detected ({cyc})"));
            }
        }
    }

    Ok(parsed)
}

pub(super) fn import_dag_cmd(args: &[String]) -> Res<i32> {
    let mut file_path: Option<String> = None;
    let mut dry_run = false;
    let mut repo_arg: Option<String> = None;
    let mut json_mode = crate::output::json_enabled();

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let (key, inline) = a
            .split_once('=')
            .map_or((a.as_str(), None), |(k, v)| (k, Some(v)));
        match key {
            "--dry-run" => dry_run = true,
            "--json" => json_mode = true,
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
                repo_arg = Some(v);
            }
            other if other.starts_with('-') => {
                return Err(unrecognized_arg(
                    a,
                    &["--dry-run", "--repo", "--json"],
                    "delegate work import-dag <FILE> [--dry-run] [--repo DIR] [--json]",
                ));
            }
            other => {
                if file_path.is_none() {
                    file_path = Some(other.to_string());
                } else {
                    return Err(format!("unexpected positional argument: {other}"));
                }
            }
        }
        i += 1;
    }

    let file_str =
        file_path.ok_or("usage: delegate work import-dag <FILE> [--dry-run] [--repo <DIR>] [--json]")?;
    let p = PathBuf::from(&file_str);
    if !p.is_file() {
        return Err(format!("file not found: {file_str}"));
    }
    let content = fs::read_to_string(&p).map_err(|e| format!("{file_str}: {e}"))?;
    let doc: Value =
        serde_json::from_str(&content).map_err(|e| format!("{file_str}: invalid JSON: {e}"))?;

    let repo_explicit = repo_arg.is_some();
    let repo = match repo_arg {
        Some(r) => normalize_repo_arg(&r)?,
        None => current_repo_str(),
    };

    let state = state_dir();
    let existing_ids: HashSet<String> = load_raw(&state).into_iter().map(|w| w.id).collect();
    let base_dir = p.parent().filter(|d| !d.as_os_str().is_empty());
    let dag_items = parse_dag_import_json(&doc, &repo, base_dir, &existing_ids)?;

    let edges: Vec<(String, String)> = dag_items
        .iter()
        .flat_map(|it| it.after.iter().map(|dep| (dep.clone(), it.key.clone())))
        .collect();

    if dry_run {
        if json_mode {
            println!(
                "{}",
                json!({
                    "dryRun": true,
                    "file": file_str,
                    "repo": repo,
                    "items": dag_items.iter().map(|it| json!({
                        "key": it.key,
                        "title": it.title,
                        "class": it.class,
                        "brief": it.brief_resolved,
                        "doneWhen": it.done_when,
                        "after": it.after,
                        "files": it.files,
                        "startArgs": it.start_args(),
                    })).collect::<Vec<_>>(),
                    "edges": edges.iter().map(|(from, to)| json!({
                        "from": from,
                        "to": to,
                    })).collect::<Vec<_>>(),
                })
            );
        } else {
            println!(
                "预览导入（--dry-run，未写入）：{} 项 · {} 条依赖边（{}）",
                dag_items.len(),
                edges.len(),
                file_str
            );
            for it in &dag_items {
                let cls = if it.class.is_empty() {
                    "缺类别"
                } else {
                    it.class.as_str()
                };
                let files_tag = if it.files.is_empty() {
                    String::new()
                } else {
                    format!(" · files={}", it.files.join(","))
                };
                let after_tag = if it.after.is_empty() {
                    "ready".to_string()
                } else {
                    format!("after={}", it.after.join(","))
                };
                println!(
                    "  [{}] {} · {} · {}{} · brief={} · auto={}",
                    it.key,
                    it.title,
                    cls,
                    after_tag,
                    files_tag,
                    it.brief_raw,
                    it.start_args().join(" ")
                );
            }
            if !edges.is_empty() {
                println!("依赖边：");
                for (from, to) in &edges {
                    println!("  {from} -> {to}");
                }
            }
        }
        return Ok(0);
    }

    fs::create_dir_all(&state).map_err(|e| format!("{}: {e}", state.display()))?;
    touch_caller_session();
    let cur_caller = caller().unwrap_or_default();
    let now_iso = iso();
    let prefetch = prefetch_reconcile_for_state(&state, &[]);

    let (created_records, outcome) = {
        let _guard = crate::locks::acquire_state(&state).map_err(|e| e.to_string())?;
        let mut items = load_raw(&state);
        let _ = migrate_legacy_locked(&state, &mut items);

        // Pre-allocate sequential W-IDs for every item in the batch so intra-batch `after`
        // references resolve cleanly regardless of declaration order.
        let mut key_to_id: HashMap<String, String> = HashMap::with_capacity(dag_items.len());
        let mut allocated: Vec<(String, String)> = Vec::with_capacity(dag_items.len());
        let mut dummy_items = items.clone();
        for it in &dag_items {
            let id = next_id_locked(&state, &dummy_items);
            dummy_items.push(WorkItem {
                id: id.clone(),
                ..Default::default()
            });
            key_to_id.insert(it.key.clone(), id.clone());
            allocated.push((it.key.clone(), id));
        }

        let mut records: Vec<Value> = Vec::with_capacity(dag_items.len());
        for (it, (_, id)) in dag_items.iter().zip(allocated.iter()) {
            let mut wait_on: Vec<String> = Vec::new();
            for dep in &it.after {
                let target_id = key_to_id
                    .get(dep)
                    .cloned()
                    .or_else(|| normalize_work_id(dep))
                    .ok_or_else(|| format!("import-dag: unresolved dependency '{dep}'"))?;
                let cond = format!("work_closed:{target_id}");
                if !wait_on.contains(&cond) {
                    wait_on.push(cond);
                }
            }
            let init_state = if wait_on.is_empty() {
                "ready"
            } else {
                "blocked"
            };
            let ad = build_auto_dispatch(&it.brief_resolved, &it.start_args(), &repo, repo_explicit)?;
            let wi = WorkItem {
                id: id.clone(),
                title: it.title.clone(),
                repo: repo.clone(),
                repo_explicit,
                state: init_state.to_string(),
                class: it.class.clone(),
                files: it.files.clone(),
                done_when: it.done_when.clone(),
                wait_on: wait_on.clone(),
                auto_dispatch: Some(ad),
                brief: it.brief_resolved.clone(),
                created_at: now_iso.clone(),
                updated_at: now_iso.clone(),
                state_since: now_iso.clone(),
                origin: format!("import-dag:{}:{}", file_str, it.key),
                caller: cur_caller.clone(),
                ..Default::default()
            };
            records.push(json!({
                "key": it.key,
                "id": id,
                "title": it.title,
                "class": it.class,
                "state": init_state,
                "waitOn": wait_on,
                "files": it.files,
                "brief": it.brief_resolved,
            }));
            items.push(wi);
        }

        let rec = reconcile_all_locked_with_prefetch(&state, &mut items, None, Some(&prefetch));
        save_raw(&state, &items)?;
        (records, rec)
    };

    let _ = emit_reconcile_events_and_dispatch(&state, &outcome);

    if json_mode {
        let mapped_edges: Vec<Value> = {
            let key_map: HashMap<&str, &str> = created_records
                .iter()
                .map(|r| (s(r, "key"), s(r, "id")))
                .collect();
            edges
                .iter()
                .map(|(from, to)| {
                    json!({
                        "fromKey": from,
                        "toKey": to,
                        "fromId": key_map.get(from.as_str()).copied().unwrap_or(from.as_str()),
                        "toId": key_map.get(to.as_str()).copied().unwrap_or(to.as_str()),
                    })
                })
                .collect()
        };
        println!(
            "{}",
            json!({
                "file": file_str,
                "repo": repo,
                "imported": created_records,
                "edges": mapped_edges,
            })
        );
    } else {
        let ids: Vec<&str> = created_records.iter().map(|r| s(r, "id")).collect();
        println!(
            "已导入 DAG {} 条工作项（{} 条依赖边）：{} · 查看：delegate work --all",
            created_records.len(),
            edges.len(),
            ids.join(", ")
        );
    }
    Ok(0)
}

