//! Two-step scout-first orchestration helpers for write tasks:
//! verbatim prose scout prompt & writer appendix templates, loose path/line scanning
//! against the scout's own snapshot tree (with git blob SHA hashing), factual footnotes
//! for missing or baseline-changed paths, natural-language scout question detection,
//! and `preEditSteps` counting.
use crate::brief_check::{self, PathMention};
use crate::common::{b, git_command, git_text, json, read, s};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

pub const SCOUT_PROMPT_TEMPLATE: &str = "\
# 只读探路：为接手改代码的同事写一份交接笔记

另一位同事将在新会话中完成下面的任务，看不到你读过的过程，只看你的回复。请只读查清现状，用自然语言把下面几件事交代清楚（可用几个简短小标题或列表，不必套固定格式，控制在 1500 字内）：
- 要改哪些文件、在哪个函数或大致行段、各处为什么要动；
- 相关的上下游调用、可照搬的现成写法、最快验证改动的测试命令、容易踩的坑（例如需同步改的旧测试）；
- 如果发现任务说明的前提与代码实际矛盾、写手没法替主控拿主意，在开头直接向主控提问说明矛盾与你的倾向，并附上已查清的事实。

## 任务说明
{{brief}}";

pub const WRITER_APPENDIX_HEADER: &str = "\n\n## 探路交接笔记\n以下是只读探路同事对现状的查证笔记（与上文任务说明冲突时以上文为准）：\n\n";

pub fn build_scout_prompt(raw_brief: &str) -> String {
    SCOUT_PROMPT_TEMPLATE.replace("{{brief}}", raw_brief)
}

/// Build the writer prompt combining the original brief, the prose scout handoff note
/// (which may already end with a factual missing-paths footnote), and an optional controller reply.
/// Returns `(composed_prompt, map_end_byte_offset)` where `map_end_byte_offset` points to the exact
/// end of the scout handoff note (before any controller reply or contract separator).
pub fn build_writer_brief_with_end(
    raw_brief: &str,
    note: &str,
    controller_reply: Option<&str>,
) -> (String, usize) {
    let mut out = format!(
        "{}{}{}",
        raw_brief.trim_end(),
        WRITER_APPENDIX_HEADER,
        note.trim()
    );
    let map_end = out.len();
    if let Some(reply) = controller_reply.map(str::trim).filter(|r| !r.is_empty()) {
        out.push_str(&format!("\n\n## 主控对探路发现的答复\n\n{reply}"));
    }
    (out, map_end)
}

/// Count tool invocations (`read`/`bash`/`tool`) before the first `edit`/`write` event.
pub fn compute_pre_edit_steps(evs: &[Value]) -> u64 {
    let mut steps = 0u64;
    for ev in evs {
        match s(ev, "e") {
            "edit" | "write" => break,
            "read" | "bash" | "tool" => steps += 1,
            _ => {}
        }
    }
    steps
}

/// Compute git blob SHA-1 (`sha1("blob <len>\0<bytes>")`) deterministically without spawning git.
pub fn git_blob_sha1(bytes: &[u8]) -> String {
    let mut hasher = sha1_smol::Sha1::new();
    let header = format!("blob {}\0", bytes.len());
    hasher.update(header.as_bytes());
    hasher.update(bytes);
    hasher.digest().to_string()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeEntry {
    File(String),
    Dir,
}

/// Snapshot tree to inspect mentioned paths and compute/compare git blob SHAs against.
pub enum TreeSource<'a> {
    /// Read directly from a worktree/directory on disk (fast, zero subprocesses).
    Dir(&'a Path),
    /// Read from a git tree object (`meta.base.tree`) in `repo`.
    GitTree { repo: &'a Path, tree: &'a str },
}

impl<'a> TreeSource<'a> {
    /// Inspect the given repo-relative paths and return existing entries with file blob SHAs.
    pub fn inspect_paths(&self, paths: &[String]) -> BTreeMap<String, TreeEntry> {
        let mut found = BTreeMap::new();
        if paths.is_empty() {
            return found;
        }
        match self {
            TreeSource::Dir(root) => {
                for p in paths {
                    if p.starts_with('/') || p.split('/').any(|c| c == "..") {
                        continue;
                    }
                    let full = root.join(p);
                    if full.is_file() {
                        if let Ok(bytes) = fs::read(&full) {
                            found.insert(p.clone(), TreeEntry::File(git_blob_sha1(&bytes)));
                        }
                    } else if full.is_dir() || full.exists() {
                        found.insert(p.clone(), TreeEntry::Dir);
                    }
                }
            }
            TreeSource::GitTree { repo, tree } => {
                // Normalize trailing slashes so `git ls-tree` inspects directory entries themselves.
                let mut norm_to_orig: BTreeMap<String, Vec<String>> = BTreeMap::new();
                let mut query: Vec<String> = Vec::new();
                for p in paths {
                    if p.starts_with('/') || p.split('/').any(|c| c == "..") {
                        continue;
                    }
                    let norm = p.trim_end_matches('/').to_string();
                    if norm.is_empty() {
                        continue;
                    }
                    let entry = norm_to_orig.entry(norm.clone()).or_default();
                    if entry.is_empty() {
                        query.push(norm);
                    }
                    if !entry.contains(p) {
                        entry.push(p.clone());
                    }
                }
                for chunk in query.chunks(200) {
                    let mut cmd = git_command();
                    cmd.arg("-C").arg(repo).args(["ls-tree", "-z", tree, "--"]);
                    for item in chunk {
                        cmd.arg(item);
                    }
                    let Ok(out) = cmd.output() else {
                        continue;
                    };
                    if !out.status.success() {
                        continue;
                    }
                    for rec in out.stdout.split(|&b| b == 0) {
                        if rec.is_empty() {
                            continue;
                        }
                        let rec_str = String::from_utf8_lossy(rec);
                        let Some((meta_part, path_part)) = rec_str.split_once('\t') else {
                            continue;
                        };
                        let mut cols = meta_part.split_whitespace();
                        let _mode = cols.next();
                        let Some(kind) = cols.next() else {
                            continue;
                        };
                        let Some(sha) = cols.next() else {
                            continue;
                        };
                        let tree_entry = if kind == "blob" {
                            TreeEntry::File(sha.to_string())
                        } else {
                            TreeEntry::Dir
                        };
                        if let Some(origs) = norm_to_orig.get(path_part) {
                            for orig in origs {
                                found.insert(orig.clone(), tree_entry.clone());
                            }
                        }
                    }
                }
            }
        }
        found
    }

    /// Compare scout-recorded blob SHAs against this tree and return sorted paths whose content
    /// changed (or disappeared) after scouting.
    pub fn diff_blobs(&self, scout_blobs: &BTreeMap<String, String>) -> Vec<String> {
        if scout_blobs.is_empty() {
            return Vec::new();
        }
        let keys: Vec<String> = scout_blobs.keys().cloned().collect();
        let current = self.inspect_paths(&keys);
        let mut changed = Vec::new();
        for (path, scout_sha) in scout_blobs {
            match current.get(path) {
                Some(TreeEntry::File(cur_sha)) if cur_sha == scout_sha => {}
                _ => changed.push(path.clone()),
            }
        }
        changed.sort();
        changed
    }
}

pub fn format_missing_paths_note(missing: &[String]) -> Option<String> {
    if missing.is_empty() {
        return None;
    }
    const MAX_LIST: usize = 20;
    let body = if missing.len() <= MAX_LIST {
        missing.join("、")
    } else {
        format!(
            "{} 等共 {} 个",
            missing[..MAX_LIST].join("、"),
            missing.len()
        )
    };
    Some(format!(
        "注：探路提及的以下路径在基线中尚不存在（可能是待新建文件或路径笔误）：{body}"
    ))
}

pub fn format_changed_paths_note(changed: &[String]) -> Option<String> {
    if changed.is_empty() {
        return None;
    }
    const MAX_LIST: usize = 20;
    let body = if changed.len() <= MAX_LIST {
        changed.join("、")
    } else {
        format!(
            "{} 等共 {} 个",
            changed[..MAX_LIST].join("、"),
            changed.len()
        )
    };
    Some(format!(
        "注：探路后以下文件在当前基线中已变动，行号可能偏移：{body}"
    ))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MapDrift {
    pub mentioned_paths: Vec<String>,
    pub drifted_files: Vec<String>,
    pub commits: Vec<String>,
}

/// Detect whether any repo-relative paths mentioned in a reused scout map changed between
/// `map_base_commit` and the writer's baseline (`writer_base_tree` / `writer_base_head`).
/// Uses the unified `brief_check::scan_path_mentions` scanner to extract paths, `git diff`
/// against the writer's snapshot tree/commit to find drifted files, and `git log --oneline`
/// against `writer_base_head` to collect concise commit summaries.
pub fn detect_map_drift(
    repo: &Path,
    map_text: &str,
    strip_roots: &[&Path],
    map_base_commit: &str,
    writer_base_tree: &str,
    writer_base_head: &str,
) -> MapDrift {
    let mentions = brief_check::scan_path_mentions(map_text, strip_roots);
    let mut mentioned_set: BTreeSet<String> = BTreeSet::new();
    for m in mentions {
        let p = m.path.trim_end_matches('/').to_string();
        if p.is_empty() || p.starts_with('/') || p.split('/').any(|c| c == "..") {
            continue;
        }
        mentioned_set.insert(p);
    }
    let mentioned_paths: Vec<String> = mentioned_set.into_iter().collect();
    let target = if !writer_base_tree.is_empty() {
        writer_base_tree
    } else {
        writer_base_head
    };
    if mentioned_paths.is_empty()
        || map_base_commit.is_empty()
        || target.is_empty()
        || map_base_commit == target
        || !repo.is_dir()
    {
        return MapDrift {
            mentioned_paths,
            drifted_files: Vec::new(),
            commits: Vec::new(),
        };
    }

    let mut drifted_set: BTreeSet<String> = BTreeSet::new();
    for chunk in mentioned_paths.chunks(200) {
        let mut cmd = git_command();
        cmd.arg("-C")
            .arg(repo)
            .args(["diff", "--name-only", "-z", map_base_commit, target, "--"]);
        for p in chunk {
            cmd.arg(p);
        }
        let Ok(out) = cmd.output() else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        for rec in out.stdout.split(|&b| b == 0) {
            if rec.is_empty() {
                continue;
            }
            let path = String::from_utf8_lossy(rec).trim().to_string();
            if !path.is_empty() {
                drifted_set.insert(path);
            }
        }
    }
    let drifted_files: Vec<String> = drifted_set.into_iter().collect();
    if drifted_files.is_empty() {
        return MapDrift {
            mentioned_paths,
            drifted_files,
            commits: Vec::new(),
        };
    }

    let mut commits: Vec<String> = Vec::new();
    if !writer_base_head.is_empty() && map_base_commit != writer_base_head {
        let range = format!("{map_base_commit}..{writer_base_head}");
        let mut cmd = git_command();
        cmd.arg("-C")
            .arg(repo)
            .args(["log", "--oneline", "--no-decorate", "-n", "20", &range, "--"]);
        for p in drifted_files.iter().take(200) {
            cmd.arg(p);
        }
        if let Ok(out) = cmd.output() {
            if out.status.success() {
                for line in String::from_utf8_lossy(&out.stdout).lines() {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        commits.push(trimmed.to_string());
                    }
                }
            }
        }
    }

    MapDrift {
        mentioned_paths,
        drifted_files,
        commits,
    }
}

pub fn format_map_drift_note(drifted_files: &[String], commits: &[String]) -> Option<String> {
    if drifted_files.is_empty() {
        return None;
    }
    const MAX_COMMITS: usize = 15;
    // Every drifted file is listed: the writer needs each one to know which parts of
    // the map to recheck. Commit subjects are only context, so they stay short.
    let files_body = drifted_files
        .iter()
        .map(|p| format!("`{p}`"))
        .collect::<Vec<_>>()
        .join("、");
    let mut lines = vec![
        "### 地图基线漂移提示".to_string(),
        "这些文件在地图之后改过，先核对再用；其余照用：".to_string(),
        format!("- 变动文件：{files_body}"),
    ];
    if !commits.is_empty() {
        lines.push("- 改动提交摘要：".to_string());
        for c in commits.iter().take(MAX_COMMITS) {
            lines.push(format!("  - {c}"));
        }
        if commits.len() > MAX_COMMITS {
            lines.push(format!("  - 等共 {} 条提交", commits.len()));
        }
    } else {
        lines.push("- 改动来源：工作区未提交改动".to_string());
    }
    Some(lines.join("\n"))
}

/// Insert a factual note line at `map_end` (the exact end of the scout handoff note in `prompt.md`).
/// Returns `(updated_prompt, inserted_bytes)`. Idempotent if `note` is already present.
pub fn insert_note_at(prompt_md: &str, map_end: Option<usize>, note: &str) -> (String, usize) {
    let trimmed_note = note.trim();
    if trimmed_note.is_empty() || prompt_md.contains(trimmed_note) {
        return (prompt_md.to_string(), 0);
    }
    let pos = map_end
        .filter(|&idx| idx <= prompt_md.len() && prompt_md.is_char_boundary(idx))
        .or_else(|| prompt_md.find("\n\n## 主控对探路发现的答复"))
        .unwrap_or_else(|| prompt_md.trim_end_matches('\n').len());
    let insertion = format!("\n\n{trimmed_note}");
    let mut out = String::with_capacity(prompt_md.len() + insertion.len());
    out.push_str(&prompt_md[..pos]);
    out.push_str(&insertion);
    out.push_str(&prompt_md[pos..]);
    (out, insertion.len())
}

/// Natural-language detection of whether a read-only scout is asking the controller to decide a
/// brief-vs-code contradiction. Because scout is strictly read-only (zero file edits), we use
/// the shared relaxed natural-language detector from `agents`.
pub fn is_scout_question(raw_map: &str) -> bool {
    crate::agents::has_natural_question(raw_map)
}

/// Returns true if the task brief itself names at least one existing path in `tree`.
pub fn brief_has_existing_paths(
    raw_brief: &str,
    tree: &TreeSource<'_>,
    strip_roots: &[&Path],
) -> bool {
    let mentions = brief_check::scan_path_mentions(raw_brief, strip_roots);
    if mentions.is_empty() {
        return false;
    }
    let paths: Vec<String> = mentions.into_iter().map(|m| m.path).collect();
    !tree.inspect_paths(&paths).is_empty()
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MapCheck {
    pub mentions: Vec<PathMention>,
    pub existing_paths: Vec<String>,
    pub missing_paths: Vec<String>,
    pub blobs: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MapOutcome {
    Accepted {
        note: String,
        is_question: bool,
        check: MapCheck,
    },
    Dropped {
        code: &'static str,
        reason: String,
        details: Vec<String>,
        blobs: BTreeMap<String, String>,
    },
}

fn is_suffix_of_any(candidate: &str, existing: &[String]) -> bool {
    let clean = candidate.trim_end_matches('/');
    existing.iter().any(|ex| {
        let ex_clean = ex.trim_end_matches('/');
        ex_clean == clean
            || ex_clean
                .strip_suffix(clean)
                .is_some_and(|prefix| prefix.ends_with('/'))
    })
}

/// Loosely evaluate a prose scout handoff note against the scout's own snapshot tree.
///
/// Never drops on formatting or missing files alone; only drops when:
/// 1. Output is empty or a content-policy refusal (no usable text);
/// 2. Extreme wrong-repo guard: >= 5 repo-style paths mentioned, 0 exist in the snapshot tree,
///    AND the task brief itself named at least one existing path.
pub fn evaluate_map(
    raw_map: &str,
    tree: &TreeSource<'_>,
    strip_roots: &[&Path],
    brief_has_existing: bool,
) -> MapOutcome {
    if raw_map.trim().is_empty() {
        return MapOutcome::Dropped {
            code: "empty_map",
            reason: "探路输出为空".to_string(),
            details: Vec::new(),
            blobs: BTreeMap::new(),
        };
    }
    if crate::agy::is_policy_refusal(raw_map) {
        return MapOutcome::Dropped {
            code: "policy_refusal",
            reason: "探路被内容策略拦截".to_string(),
            details: Vec::new(),
            blobs: BTreeMap::new(),
        };
    }

    let mentions = brief_check::scan_path_mentions(raw_map, strip_roots);
    let paths: Vec<String> = mentions.iter().map(|m| m.path.clone()).collect();
    let inspected = tree.inspect_paths(&paths);

    let mut existing_paths = Vec::new();
    let mut blobs = BTreeMap::new();
    for p in &paths {
        if let Some(entry) = inspected.get(p) {
            existing_paths.push(p.clone());
            if let TreeEntry::File(sha) = entry {
                blobs.insert(p.clone(), sha.clone());
            }
        }
    }

    let mut missing_paths = Vec::new();
    for p in &paths {
        if inspected.contains_key(p) {
            continue;
        }
        // Only treat repo-style file paths (with `/` and a recognized extension, not a shorthand
        // suffix of an already-found existing path) as missing baseline files.
        if !p.contains('/') || !brief_check::has_known_file_extension(p) {
            continue;
        }
        if is_suffix_of_any(p, &existing_paths) {
            continue;
        }
        missing_paths.push(p.clone());
    }

    if existing_paths.is_empty() && missing_paths.len() >= 5 && brief_has_existing {
        let preview = missing_paths
            .iter()
            .take(5)
            .cloned()
            .collect::<Vec<_>>()
            .join("、");
        return MapOutcome::Dropped {
            code: "wrong_repo_paths",
            reason: format!(
                "探路提及 {} 个仓内样式路径但基线中现存 0 个（任务说明含现存文件）：{preview}",
                missing_paths.len()
            ),
            details: missing_paths,
            blobs,
        };
    }

    let mut note = raw_map.trim().to_string();
    if let Some(footnote) = format_missing_paths_note(&missing_paths) {
        note.push_str("\n\n");
        note.push_str(&footnote);
    }
    let is_question = is_scout_question(raw_map);

    MapOutcome::Accepted {
        note,
        is_question,
        check: MapCheck {
            mentions,
            existing_paths,
            missing_paths,
            blobs,
        },
    }
}

/// Lookback window (6 hours) when scanning same-repo runs for reusable scout/review maps.
pub const REUSABLE_MAP_WINDOW_SECS: i64 = 6 * 3600;
/// Maximum number of reusable-map preflight hints emitted on stderr.
pub const MAX_REUSABLE_MAP_HINTS: usize = 2;

/// Collect deduplicated root directories (including canonicalized forms) from a run's `meta.json`
/// so absolute and `file://` path mentions in a map can be stripped to repo-relative paths.
pub fn collect_map_source_roots(meta: &Value) -> Vec<String> {
    let mut source_roots: Vec<String> = Vec::new();
    let mut push_root = |raw: &str| {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        let owned = trimmed.to_string();
        if !source_roots.contains(&owned) {
            source_roots.push(owned);
        }
        let p = Path::new(trimmed);
        if p.exists() {
            if let Ok(canon) = fs::canonicalize(p) {
                let cstr = canon.to_string_lossy().into_owned();
                if !cstr.is_empty() && !source_roots.contains(&cstr) {
                    source_roots.push(cstr);
                }
            }
        }
    };
    push_root(s(&meta["worktree"], "path"));
    push_root(s(meta, "workdir"));
    push_root(s(&meta["worktree"], "source"));
    push_root(s(meta, "top"));
    source_roots
}

/// Resolve the baseline commit SHA recorded on a scout/review run (for drift detection).
pub fn resolve_map_base_commit(
    run_dir: &Path,
    archive_dir: Option<&Path>,
    meta: &Value,
    repo: Option<&Path>,
) -> String {
    let wt_base = [
        Some(run_dir.join("worktree-base-commit")),
        archive_dir.map(|d| d.join("worktree-base-commit")),
    ]
    .into_iter()
    .flatten()
    .find(|p| p.is_file())
    .map(|p| read(&p).trim().to_string())
    .unwrap_or_default();
    let base_head = s(&meta["base"], "head").to_string();
    let net_base = s(meta, "netBase").to_string();
    let candidates = [wt_base, base_head, net_base];
    if let Some(top) = repo {
        candidates
            .iter()
            .find(|sha| {
                !sha.is_empty()
                    && crate::launch::git_object_type(top, sha).as_deref() == Some("commit")
            })
            .cloned()
            .or_else(|| candidates.into_iter().find(|sha| !sha.is_empty()))
            .unwrap_or_default()
    } else {
        candidates
            .into_iter()
            .find(|sha| !sha.is_empty())
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReusableMapKind {
    Finished {
        same_head: bool,
        drifted_count: usize,
        overlap_drifted: bool,
    },
    Running,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReusableMapCandidate {
    pub run_id: String,
    pub map_arg: String,
    pub kind: ReusableMapKind,
    pub exact_overlap: usize,
    pub dir_overlap: usize,
    pub overlap_count: usize,
    pub started_ns: u64,
}

#[derive(Debug, Clone, Default)]
struct PathFingerprint {
    files: BTreeSet<String>,
    dirs: BTreeSet<String>,
    all: BTreeSet<String>,
}

fn build_strip_roots(top: &Path, extra_roots: &[String]) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut push = |p: &Path| {
        if p.as_os_str().is_empty() {
            return;
        }
        if !roots.iter().any(|r| r == p) {
            roots.push(p.to_path_buf());
        }
        if let Ok(canon) = fs::canonicalize(p) {
            if !roots.iter().any(|r| r == &canon) {
                roots.push(canon);
            }
        }
    };
    push(top);
    for raw in extra_roots {
        if !raw.trim().is_empty() {
            push(Path::new(raw.trim()));
        }
    }
    roots
}

fn extract_path_fingerprint(text: &str, top: &Path, strip_roots: &[&Path]) -> PathFingerprint {
    let mut fp = PathFingerprint::default();
    for m in brief_check::scan_path_mentions(text, strip_roots) {
        let raw_is_dir = m.path.ends_with('/');
        let norm = m.path.trim_end_matches('/').to_string();
        if norm.is_empty() || norm.starts_with('/') || norm.split('/').any(|c| c == "..") {
            continue;
        }
        fp.all.insert(norm.clone());
        let full = top.join(&norm);
        let is_dir = raw_is_dir
            || full.is_dir()
            || (!full.is_file() && !brief_check::has_known_file_extension(&norm));
        if is_dir {
            fp.dirs.insert(norm);
        } else {
            fp.files.insert(norm.clone());
            if let Some((parent, _)) = norm.rsplit_once('/') {
                if !parent.is_empty() {
                    fp.dirs.insert(parent.to_string());
                }
            }
        }
    }
    fp
}

struct OverlapStats {
    exact_files: BTreeSet<String>,
    dir_overlaps: BTreeSet<String>,
}

impl OverlapStats {
    fn is_significant(&self) -> bool {
        !self.exact_files.is_empty() || self.dir_overlaps.len() >= 2
    }

    fn overlap_count(&self) -> usize {
        if !self.exact_files.is_empty() {
            self.exact_files.len()
        } else {
            self.dir_overlaps.len()
        }
    }
}

fn compute_path_overlap(brief: &PathFingerprint, cand: &PathFingerprint) -> OverlapStats {
    let exact_files: BTreeSet<String> = brief.files.intersection(&cand.files).cloned().collect();
    let mut dir_overlaps: BTreeSet<String> = brief.dirs.intersection(&cand.dirs).cloned().collect();

    for d in &brief.dirs {
        let prefix = format!("{d}/");
        if cand.all.iter().any(|p| p.starts_with(&prefix)) {
            dir_overlaps.insert(d.clone());
        }
    }
    for d in &cand.dirs {
        let prefix = format!("{d}/");
        if brief.all.iter().any(|p| p.starts_with(&prefix)) {
            dir_overlaps.insert(d.clone());
        }
    }

    OverlapStats {
        exact_files,
        dir_overlaps,
    }
}

fn same_repo_for_candidate(meta: &Value, current_repo_key: &str, top: &Path) -> bool {
    if let Some(rk) = meta["repoKey"].as_str().filter(|v| !v.is_empty()) {
        return !current_repo_key.is_empty() && rk == current_repo_key;
    }
    for field in [
        s(&meta["worktree"], "source"),
        s(meta, "top"),
        s(meta, "workdir"),
    ] {
        if field.is_empty() {
            continue;
        }
        let p = Path::new(field);
        let key = crate::launch::repo_key(p);
        if !current_repo_key.is_empty() && !key.is_empty() && key == current_repo_key {
            return true;
        }
        let norm_top = fs::canonicalize(top).unwrap_or_else(|_| top.to_path_buf());
        let norm_p = fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        if norm_top == norm_p {
            return true;
        }
    }
    false
}

fn candidate_run_id(run_dir: &Path, meta: &Value) -> String {
    let r = s(meta, "run");
    if !r.is_empty() {
        r.to_string()
    } else {
        run_dir
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    }
}

/// Pure-local, zero-model preflight scan of same-repo runs within the last 6 hours to find
/// reusable completed maps (read-only `scout`/`review` results or produced `scout-map.md`)
/// and active `scout`/`探路-*` runs whose paths significantly overlap `prompt`.
/// Returns at most `MAX_REUSABLE_MAP_HINTS` (2) highest-ranked candidates.
pub fn discover_reusable_maps(
    prompt: &str,
    top: &Path,
    candidate_runs: &[PathBuf],
) -> Vec<ReusableMapCandidate> {
    let brief_roots = build_strip_roots(top, &[]);
    let brief_root_refs: Vec<&Path> = brief_roots.iter().map(PathBuf::as_path).collect();
    let brief_fp = extract_path_fingerprint(prompt, top, &brief_root_refs);
    if brief_fp.all.is_empty() {
        return Vec::new();
    }

    let current_repo_key = crate::launch::repo_key(top);
    let current_head = git_text(top, &["rev-parse", "-q", "--verify", "HEAD^{commit}"])
        .unwrap_or_default();

    let mut seen_sources: BTreeSet<String> = BTreeSet::new();
    let mut results: Vec<ReusableMapCandidate> = Vec::new();

    // Pass 1: read-only scout/review runs (both active and finished), including auto-created `探路-*`.
    for run_dir in candidate_runs {
        let meta = json(run_dir.join("meta.json"));
        if !meta.is_object() {
            continue;
        }
        if !same_repo_for_candidate(&meta, &current_repo_key, top) {
            continue;
        }
        if !crate::runs::age_seconds(&meta).is_some_and(|age| age <= REUSABLE_MAP_WINDOW_SECS) {
            continue;
        }
        if s(&meta, "mode") != "read-only"
            || !(matches!(s(&meta, "tier"), "scout" | "review") || b(&meta, "scoutForWrite"))
        {
            continue;
        }
        let run_id = candidate_run_id(run_dir, &meta);
        if run_id.is_empty() || seen_sources.contains(&run_id) {
            continue;
        }
        let st = crate::runs::state(run_dir);
        let extra_roots = collect_map_source_roots(&meta);
        let root_bufs = build_strip_roots(top, &extra_roots);
        let root_refs: Vec<&Path> = root_bufs.iter().map(PathBuf::as_path).collect();
        let started_ns = meta["startedNs"].as_u64().unwrap_or(0);

        if crate::runs::active(&st) {
            let brief_text = {
                let raw = read(run_dir.join("raw-brief.md"));
                if !raw.trim().is_empty() {
                    raw
                } else {
                    read(run_dir.join("prompt.md"))
                }
            };
            if brief_text.trim().is_empty() {
                continue;
            }
            let cand_fp = extract_path_fingerprint(&brief_text, top, &root_refs);
            let overlap = compute_path_overlap(&brief_fp, &cand_fp);
            if !overlap.is_significant() {
                continue;
            }
            seen_sources.insert(run_id.clone());
            results.push(ReusableMapCandidate {
                map_arg: run_id.clone(),
                run_id,
                kind: ReusableMapKind::Running,
                exact_overlap: overlap.exact_files.len(),
                dir_overlap: overlap.dir_overlaps.len(),
                overlap_count: overlap.overlap_count(),
                started_ns,
            });
        } else if matches!(st.as_str(), "delivered" | "answered") {
            let sum = json(run_dir.join("summary.json"));
            if b(&sum, "policyRefused") || b(&sum, "policyRefusal") {
                continue;
            }
            let result_text = read(run_dir.join("result.md"));
            if result_text.trim().is_empty() || crate::agy::is_policy_refusal(&result_text) {
                continue;
            }
            let cand_fp = extract_path_fingerprint(&result_text, top, &root_refs);
            let overlap = compute_path_overlap(&brief_fp, &cand_fp);
            if !overlap.is_significant() {
                continue;
            }
            let base_commit = resolve_map_base_commit(run_dir, None, &meta, Some(top));
            let meta_base_head = s(&meta["base"], "head");
            let meta_net_base = s(&meta, "netBase");
            let exact_same_commit =
                !current_head.is_empty() && !base_commit.is_empty() && base_commit == current_head;
            let (drifted_count, overlap_drifted) =
                if exact_same_commit || base_commit.is_empty() || current_head.is_empty() {
                    (0, false)
                } else {
                    let drift = detect_map_drift(
                        top,
                        &result_text,
                        &root_refs,
                        &base_commit,
                        "",
                        &current_head,
                    );
                    let hit_overlap = drift
                        .drifted_files
                        .iter()
                        .any(|f| overlap.exact_files.contains(f) || brief_fp.files.contains(f));
                    (drift.drifted_files.len(), hit_overlap)
                };
            let same_head = exact_same_commit
                || (!current_head.is_empty()
                    && drifted_count == 0
                    && (meta_base_head == current_head
                        || meta_net_base == current_head
                        || (!base_commit.is_empty()
                            && git_text(
                                top,
                                &["rev-parse", "-q", "--verify", &format!("{base_commit}^")],
                            )
                            .ok()
                            .as_deref()
                                == Some(current_head.as_str()))));
            seen_sources.insert(run_id.clone());
            results.push(ReusableMapCandidate {
                map_arg: run_id.clone(),
                run_id,
                kind: ReusableMapKind::Finished {
                    same_head,
                    drifted_count,
                    overlap_drifted,
                },
                exact_overlap: overlap.exact_files.len(),
                dir_overlap: overlap.dir_overlaps.len(),
                overlap_count: overlap.overlap_count(),
                started_ns,
            });
        }
    }

    // Pass 2: write runs that already produced a non-dropped `scout-map.md` whose source scout
    // wasn't already discovered in Pass 1 (e.g. original scout run was cleaned or came from a file).
    for run_dir in candidate_runs {
        let meta = json(run_dir.join("meta.json"));
        if !meta.is_object() || s(&meta, "mode") != "write" {
            continue;
        }
        if !same_repo_for_candidate(&meta, &current_repo_key, top) {
            continue;
        }
        if !crate::runs::age_seconds(&meta).is_some_and(|age| age <= REUSABLE_MAP_WINDOW_SECS) {
            continue;
        }
        if s(&meta["scout"], "status") == "dropped" {
            continue;
        }
        let map_file = run_dir.join("scout-map.md");
        if !map_file.is_file() {
            continue;
        }
        let source_key = {
            let sr = s(&meta, "scoutRun");
            if !sr.is_empty() {
                sr.to_string()
            } else {
                let ms = s(&meta, "mapSource");
                if !ms.is_empty() {
                    ms.to_string()
                } else {
                    candidate_run_id(run_dir, &meta)
                }
            }
        };
        if source_key.is_empty() || seen_sources.contains(&source_key) {
            continue;
        }
        let map_text = read(&map_file);
        if map_text.trim().is_empty() || crate::agy::is_policy_refusal(&map_text) {
            continue;
        }
        let mut extra_roots = collect_map_source_roots(&meta);
        for sr in crate::common::strings(&meta["scout"]["sourceRoots"]) {
            if !sr.is_empty() && !extra_roots.contains(&sr) {
                extra_roots.push(sr);
            }
        }
        let root_bufs = build_strip_roots(top, &extra_roots);
        let root_refs: Vec<&Path> = root_bufs.iter().map(PathBuf::as_path).collect();
        let cand_fp = extract_path_fingerprint(&map_text, top, &root_refs);
        let overlap = compute_path_overlap(&brief_fp, &cand_fp);
        if !overlap.is_significant() {
            continue;
        }
        let base_commit = {
            let mb = s(&meta, "mapBaseCommit");
            if !mb.is_empty() {
                mb.to_string()
            } else {
                let smb = s(&meta["scout"], "mapBaseCommit");
                if !smb.is_empty() {
                    smb.to_string()
                } else {
                    resolve_map_base_commit(run_dir, None, &meta, Some(top))
                }
            }
        };
        let meta_base_head = s(&meta["base"], "head");
        let meta_net_base = s(&meta, "netBase");
        let exact_same_commit =
            !current_head.is_empty() && !base_commit.is_empty() && base_commit == current_head;
        let (drifted_count, overlap_drifted) =
            if exact_same_commit || base_commit.is_empty() || current_head.is_empty() {
                (0, false)
            } else {
                let drift = detect_map_drift(
                    top,
                    &map_text,
                    &root_refs,
                    &base_commit,
                    "",
                    &current_head,
                );
                let hit_overlap = drift
                    .drifted_files
                    .iter()
                    .any(|f| overlap.exact_files.contains(f) || brief_fp.files.contains(f));
                (drift.drifted_files.len(), hit_overlap)
            };
        let same_head = exact_same_commit
            || (!current_head.is_empty()
                && drifted_count == 0
                && (meta_base_head == current_head
                    || meta_net_base == current_head
                    || (!base_commit.is_empty()
                        && git_text(
                            top,
                            &["rev-parse", "-q", "--verify", &format!("{base_commit}^")],
                        )
                        .ok()
                        .as_deref()
                            == Some(current_head.as_str()))));
        let map_arg = map_file.to_string_lossy().into_owned();
        let label = format!("{}/scout-map.md", candidate_run_id(run_dir, &meta));
        let started_ns = meta["startedNs"].as_u64().unwrap_or(0);
        seen_sources.insert(source_key);
        results.push(ReusableMapCandidate {
            run_id: label,
            map_arg,
            kind: ReusableMapKind::Finished {
                same_head,
                drifted_count,
                overlap_drifted,
            },
            exact_overlap: overlap.exact_files.len(),
            dir_overlap: overlap.dir_overlaps.len(),
            overlap_count: overlap.overlap_count(),
            started_ns,
        });
    }

    results.sort_by_key(|c| {
        let (overlap_drifted, heavy_drift, not_fresh, drifted_count) = match c.kind {
            ReusableMapKind::Finished {
                same_head,
                drifted_count,
                overlap_drifted,
            } => (overlap_drifted, drifted_count > 5, !same_head, drifted_count),
            ReusableMapKind::Running => (false, false, false, 0),
        };
        (
            overlap_drifted,
            heavy_drift,
            std::cmp::Reverse(c.exact_overlap),
            std::cmp::Reverse(c.dir_overlap),
            not_fresh,
            drifted_count,
            std::cmp::Reverse(c.started_ns),
        )
    });
    results.truncate(MAX_REUSABLE_MAP_HINTS);
    results
}

pub fn format_reusable_map_hints(candidates: &[ReusableMapCandidate]) -> Vec<String> {
    candidates
        .iter()
        .take(MAX_REUSABLE_MAP_HINTS)
        .map(|c| match c.kind {
            ReusableMapKind::Finished {
                same_head,
                drifted_count,
                ..
            } => {
                let drift_label = if same_head {
                    "同 HEAD".to_string()
                } else {
                    format!("漂移 {drifted_count} 文件")
                };
                format!(
                    "可复用地图：{}（重叠 {} 路径，{drift_label}）· 下次可传 --map {} 省探路",
                    c.run_id, c.overlap_count, c.map_arg
                )
            }
            ReusableMapKind::Running => format!(
                "运行中探路：{}（重叠 {} 路径）· 可传 --map {} 共享等待同一张地图",
                c.run_id, c.overlap_count, c.map_arg
            ),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "delegate-scout-prose-{}-{}-{}",
            tag,
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_files(root: &Path, paths: &[&str]) {
        for rel in paths {
            let full = root.join(rel);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&full, format!("// fixture {rel}\n")).unwrap();
        }
    }

    #[test]
    fn scout_prompt_matches_verbatim_prose_handoff_spec() {
        let prompt = build_scout_prompt("修复某处竞态");
        assert!(prompt.starts_with("# 只读探路：为接手改代码的同事写一份交接笔记\n"));
        assert!(prompt.contains("控制在 1500 字内"));
        assert!(prompt.contains("## 任务说明\n修复某处竞态"));
        assert!(!prompt.contains("## L0"));
        assert!(!prompt.contains("## L1"));
        assert!(!prompt.contains("::"));
    }

    #[test]
    fn real_discard_fixtures_are_all_accepted_with_paths_extracted() {
        let dm_gc = include_str!("../../../tests/fixtures/scout/dm-gc.md");
        let agy_auto = include_str!("../../../tests/fixtures/scout/agy-auto-switch.md");
        let dev_heal = include_str!("../../../tests/fixtures/scout/dev-self-heal.md");
        let ops_login = include_str!("../../../tests/fixtures/scout/ops-auth-provider.md");

        // 1. dm-gc (against aia-skills style repo)
        let dir_dm = temp_dir("dm-gc");
        write_files(
            &dir_dm,
            &[
                "crates/delegate/src/main.rs",
                "crates/delegate/src/gc.rs",
                "crates/delegate/src/runs.rs",
                "crates/delegate/src/work.rs",
                "crates/delegate/src/disk.rs",
                "skills/delegate/SKILL.md",
                "skills/delegate/references/commands.md",
                "skills/delegate/references/model-routing.md",
                "tests/test_delegate.py",
                "CHANGELOG.md",
            ],
        );
        match evaluate_map(dm_gc, &TreeSource::Dir(&dir_dm), &[dir_dm.as_path()], true) {
            MapOutcome::Accepted {
                note,
                is_question,
                check,
            } => {
                assert!(!is_question, "dm-gc should not be flagged as question");
                for expected in [
                    "crates/delegate/src/main.rs",
                    "crates/delegate/src/gc.rs",
                    "crates/delegate/src/runs.rs",
                    "crates/delegate/src/disk.rs",
                    "skills/delegate/SKILL.md",
                    "CHANGELOG.md",
                ] {
                    assert!(
                        check.blobs.contains_key(expected),
                        "dm-gc missing blob for {expected}; got {:?}",
                        check.blobs.keys().collect::<Vec<_>>()
                    );
                }
                assert!(
                    check
                        .missing_paths
                        .contains(&"tests/test_delegate_auto_gc.py".to_string()),
                    "dm-gc should note pending new test file: {:?}",
                    check.missing_paths
                );
                assert!(note.contains("注：探路提及的以下路径在基线中尚不存在"));
                assert!(note.contains("tests/test_delegate_auto_gc.py"));
                // Shorthand `references/commands.md` is a suffix of existing `skills/delegate/references/commands.md`
                assert!(
                    !check
                        .missing_paths
                        .contains(&"references/commands.md".to_string())
                );
            }
            MapOutcome::Dropped { reason, .. } => panic!("dm-gc unexpectedly dropped: {reason}"),
        }
        let _ = fs::remove_dir_all(&dir_dm);

        // 2. agy-auto-switch (Markdown links + file:// + multi-range)
        let dir_agy = temp_dir("agy-auto");
        write_files(
            &dir_agy,
            &[
                "crates/delegate/src/config.rs",
                "crates/delegate/src/agy_accounts.rs",
                "crates/delegate/src/agents.rs",
                "crates/delegate/src/supervise.rs",
                "crates/delegate/src/review.rs",
                "crates/delegate/src/usage.rs",
                "crates/delegate-tui/src/main.rs",
                "crates/delegate-tui/src/model.rs",
                "tests/test_delegate_agy_sticky.py",
                "skills/delegate/references/agy-accounts.md",
                "CHANGELOG.md",
            ],
        );
        match evaluate_map(
            agy_auto,
            &TreeSource::Dir(&dir_agy),
            &[dir_agy.as_path()],
            true,
        ) {
            MapOutcome::Accepted {
                is_question, check, ..
            } => {
                assert!(!is_question, "agy-auto should not be flagged as question");
                for expected in [
                    "crates/delegate/src/config.rs",
                    "crates/delegate/src/agy_accounts.rs",
                    "crates/delegate/src/supervise.rs",
                    "crates/delegate-tui/src/main.rs",
                    "crates/delegate-tui/src/model.rs",
                ] {
                    assert!(
                        check.blobs.contains_key(expected),
                        "agy-auto missing blob for {expected}"
                    );
                }
            }
            MapOutcome::Dropped { reason, .. } => panic!("agy-auto unexpectedly dropped: {reason}"),
        }
        let _ = fs::remove_dir_all(&dir_agy);

        // 3. dev-self-heal (norvane repo)
        let dir_dev = temp_dir("dev-heal");
        write_files(
            &dir_dev,
            &[
                "manage.sh",
                "scripts/run-delegated.sh",
                "apps/aiaxiom-server/src/server/threads/harness_change.rs",
                "apps/aiaxiom-server/src/server/error_log.rs",
                "apps/web/src/lib/devLogin.ts",
                "apps/web/src/pages/Auth.tsx",
                "apps/web/src/pages/home/AccountMenu.tsx",
                "apps/web/src/i18n/zh/Auth.ts",
                "apps/web/src/i18n/en/Auth.ts",
                "docs/reference/dev-maintenance.md",
            ],
        );
        match evaluate_map(
            dev_heal,
            &TreeSource::Dir(&dir_dev),
            &[dir_dev.as_path()],
            true,
        ) {
            MapOutcome::Accepted {
                is_question, check, ..
            } => {
                assert!(!is_question, "dev-heal should not be flagged as question");
                for expected in [
                    "manage.sh",
                    "scripts/run-delegated.sh",
                    "apps/aiaxiom-server/src/server/threads/harness_change.rs",
                    "apps/web/src/pages/Auth.tsx",
                    "docs/reference/dev-maintenance.md",
                ] {
                    assert!(
                        check.blobs.contains_key(expected),
                        "dev-heal missing blob for {expected}"
                    );
                }
            }
            MapOutcome::Dropped { reason, .. } => panic!("dev-heal unexpectedly dropped: {reason}"),
        }
        let _ = fs::remove_dir_all(&dir_dev);

        // 4. ops-auth-provider (norvane repo, backticks + pending new module)
        let dir_ops = temp_dir("ops-login");
        write_files(
            &dir_ops,
            &[
                "apps/aiaxiom-server/src/server/ops.rs",
                "apps/aiaxiom-server/src/server/oauth/mod.rs",
                "crates/control-plane/src/oauth/mod.rs",
                "scripts/alpha.sh",
                "docs/reference/dev-maintenance.md",
            ],
        );
        match evaluate_map(
            ops_login,
            &TreeSource::Dir(&dir_ops),
            &[dir_ops.as_path()],
            true,
        ) {
            MapOutcome::Accepted {
                note,
                is_question,
                check,
            } => {
                assert!(!is_question, "ops-login should not be flagged as question");
                for expected in [
                    "apps/aiaxiom-server/src/server/ops.rs",
                    "crates/control-plane/src/oauth/mod.rs",
                    "scripts/alpha.sh",
                    "docs/reference/dev-maintenance.md",
                ] {
                    assert!(
                        check.blobs.contains_key(expected),
                        "ops-login missing blob for {expected}"
                    );
                }
                assert!(
                    check
                        .missing_paths
                        .contains(&"apps/aiaxiom-server/src/server/ops/auth_provider.rs".to_string())
                );
                assert!(note.contains("apps/aiaxiom-server/src/server/ops/auth_provider.rs"));
            }
            MapOutcome::Dropped { reason, .. } => {
                panic!("ops-login unexpectedly dropped: {reason}")
            }
        }
        let _ = fs::remove_dir_all(&dir_ops);
    }

    #[test]
    fn wrong_repo_drop_requires_5_missing_zero_existing_and_brief_existing() {
        let dir = temp_dir("wrong-repo");
        write_files(&dir, &["src/real.rs"]);
        let map5 = "要改 `other/a.rs`、`other/b.rs`、`other/c.rs`、`other/d.rs` 和 `other/e.rs`。";

        // 5 missing + 0 existing + brief has existing -> DROPPED with concrete details
        match evaluate_map(map5, &TreeSource::Dir(&dir), &[dir.as_path()], true) {
            MapOutcome::Dropped {
                code,
                reason,
                details,
                ..
            } => {
                assert_eq!(code, "wrong_repo_paths");
                assert!(reason.contains("5 个仓内样式路径"));
                assert_eq!(details.len(), 5);
                assert!(details.contains(&"other/a.rs".to_string()));
            }
            MapOutcome::Accepted { .. } => panic!("expected wrong_repo_paths drop"),
        }

        // Brief has NO existing paths -> ACCEPTED (might be a brand-new scaffold task)
        assert!(matches!(
            evaluate_map(map5, &TreeSource::Dir(&dir), &[dir.as_path()], false),
            MapOutcome::Accepted { .. }
        ));

        // Only 4 missing paths -> ACCEPTED with factual footnote
        let map4 = "要改 `other/a.rs`、`other/b.rs`、`other/c.rs`、`other/d.rs`。";
        assert!(matches!(
            evaluate_map(map4, &TreeSource::Dir(&dir), &[dir.as_path()], true),
            MapOutcome::Accepted { .. }
        ));

        // At least 1 existing path -> ACCEPTED even with 5 missing
        let map5_plus_1 = format!("{map5}\n参考 `src/real.rs`。");
        assert!(matches!(
            evaluate_map(&map5_plus_1, &TreeSource::Dir(&dir), &[dir.as_path()], true),
            MapOutcome::Accepted { .. }
        ));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scout_question_detects_natural_questions_and_avoids_false_positives() {
        // Explicit & natural questions
        assert!(is_scout_question("需要主控决定\n说明说改 old_alpha，但代码只有 alpha_fn。"));
        assert!(is_scout_question("## **Needs a decision**\nShould we drop `--org`?"));
        assert!(is_scout_question(
            "开工前请主控确认：auth_providers 表没有 organization_id 列，是否去掉 --org？\n\n### 已查清的事实\n..."
        ));
        assert!(is_scout_question(
            "发现任务前提与现状矛盾：alpha.sh 没有 ops 子命令，倾向改用 alpha server ops，请问按哪种方案推进？\n\n细节如下。"
        ));
        assert!(is_scout_question(
            "### 查证结果\n代码在 `src/alpha.rs` (L1-10)。\n\n综上，请问主控倾向方案 A 还是方案 B？"
        ));
        assert!(is_scout_question(
            "auth_providers 表没有 organization_id 列，需要主控决定。"
        ));
        assert!(is_scout_question(
            "不同方案需要主控拍板，请确认选 A 还是 B。"
        ));
        assert!(is_scout_question(
            "无法确定实现方式需要主控决定。"
        ));

        // Normal handoff notes must NOT trigger question
        assert!(!is_scout_question(
            "### 改动位置\n1. `src/alpha.rs` 的 `alpha_fn` (L1-3)：更新返回值。\n\n### 测试\n运行 `cargo test`。"
        ));
        assert!(!is_scout_question(
            "### 为什么需要改这里？\n因为旧接口会丢掉错误信息。\n\n### 落点\n改 `src/alpha.rs`。"
        ));
        assert!(!is_scout_question(
            "现状清晰，无需主控确认，写手可直接按说明修改 `src/alpha.rs`。"
        ));
        assert!(!is_scout_question(
            "无矛盾需要主控拍板。\n\n### 改动位置\n改 `src/alpha.rs`。"
        ));
        assert!(!is_scout_question(
            "现状查清，没有需要主控拍板或决定的分歧，也不需要向主控提问。\n\n### 改动位置\n改 `src/alpha.rs`。"
        ));
        assert!(!is_scout_question(
            "没有问题需要主控决定，写手可直接开工。"
        ));
        assert!(!is_scout_question(
            "不需要主控拍板，按原计划推进即可。"
        ));
        assert!(!is_scout_question(
            "查证完毕，无不符之处。\n\n```md\n需要主控决定（代码块内示例，忽略）\n```\n\n测试命令：`true`。"
        ));
    }

    #[test]
    fn insert_note_at_respects_map_end_even_with_horizontal_rules_inside_map() {
        let (composed, map_end) = build_writer_brief_with_end(
            "任务说明",
            "第一段\n\n---\n\n第二段",
            Some("主控答复内容"),
        );
        let full = format!("{composed}\n\n---\n合同内容\n");
        let changed_note = format_changed_paths_note(&["src/alpha.rs".into()]).unwrap();
        let (updated, delta) = insert_note_at(&full, Some(map_end), &changed_note);
        assert!(delta > 0);
        let idx_second = updated.find("第二段").unwrap();
        let idx_note = updated.find(&changed_note).unwrap();
        let idx_reply = updated.find("## 主控对探路发现的答复").unwrap();
        assert!(idx_second < idx_note && idx_note < idx_reply);
        // Idempotent on second call
        let (updated2, delta2) = insert_note_at(&updated, Some(map_end + delta), &changed_note);
        assert_eq!(delta2, 0);
        assert_eq!(updated2, updated);
    }

    #[test]
    fn counts_pre_edit_steps_before_first_edit_or_write() {
        let evs = vec![
            json!({"e":"session","id":"s1"}),
            json!({"e":"read","path":"a.rs"}),
            json!({"e":"tool","tool":"grep","arg":"foo"}),
            json!({"e":"bash","cmd":"ls"}),
            json!({"e":"bash_done","ok":true}),
            json!({"e":"turn","model":"m"}),
            json!({"e":"edit","path":"a.rs"}),
            json!({"e":"read","path":"b.rs"}),
            json!({"e":"write","path":"c.rs"}),
        ];
        assert_eq!(compute_pre_edit_steps(&evs), 3);
    }

    fn git_ok(repo: &Path, args: &[&str]) -> String {
        let out = git_command()
            .arg("-C")
            .arg(repo)
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
            .args(args)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn detect_map_drift_tracks_only_mentioned_files_and_synthetic_worktree_base() {
        let repo = temp_dir("map-drift");
        git_ok(&repo, &["init", "-q"]);
        write_files(&repo, &["src/alpha.rs", "src/beta.rs", "src/other.rs"]);
        git_ok(&repo, &["add", "-A"]);
        git_ok(&repo, &["commit", "-qm", "init base"]);
        let c1 = git_ok(&repo, &["rev-parse", "HEAD"]);
        let c1_tree = git_ok(&repo, &["rev-parse", "HEAD^{tree}"]);
        // Simulate a scout run's synthetic worktree-base-commit (same tree, parent = c1).
        let scout_wt_base = git_ok(
            &repo,
            &["commit-tree", &c1_tree, "-p", &c1, "-m", "delegate: working tree"],
        );

        let map_text = "查看 [src/alpha.rs](src/alpha.rs#L1-L3) 与 `src/beta.rs`。";

        // 1. No drift at same commit
        let d0 = detect_map_drift(&repo, map_text, &[&repo], &scout_wt_base, &c1_tree, &c1);
        assert!(d0.drifted_files.is_empty());
        assert!(d0.commits.is_empty());
        assert!(format_map_drift_note(&d0.drifted_files, &d0.commits).is_none());

        // 2. Unrelated file changes -> still no drift
        fs::write(repo.join("src/other.rs"), "// touched other\n").unwrap();
        git_ok(&repo, &["commit", "-qam", "touch unrelated other.rs"]);
        let c2 = git_ok(&repo, &["rev-parse", "HEAD"]);
        let c2_tree = git_ok(&repo, &["rev-parse", "HEAD^{tree}"]);
        let d1 = detect_map_drift(&repo, map_text, &[&repo], &scout_wt_base, &c2_tree, &c2);
        assert!(d1.drifted_files.is_empty());

        // 3. Mentioned file changes -> drift detected with commit summary (no synthetic commit)
        fs::write(repo.join("src/alpha.rs"), "// updated alpha\n").unwrap();
        git_ok(&repo, &["commit", "-qam", "update alpha implementation"]);
        let c3 = git_ok(&repo, &["rev-parse", "HEAD"]);
        let c3_tree = git_ok(&repo, &["rev-parse", "HEAD^{tree}"]);
        let d2 = detect_map_drift(&repo, map_text, &[&repo], &scout_wt_base, &c3_tree, &c3);
        assert_eq!(d2.drifted_files, vec!["src/alpha.rs".to_string()]);
        assert_eq!(d2.commits.len(), 1);
        assert!(d2.commits[0].contains("update alpha implementation"));
        assert!(!d2.commits[0].contains("delegate: working tree"));

        let note = format_map_drift_note(&d2.drifted_files, &d2.commits).unwrap();
        assert!(note.contains("这些文件在地图之后改过，先核对再用；其余照用"));
        assert!(note.contains("`src/alpha.rs`"));
        assert!(note.contains("update alpha implementation"));

        let (composed, map_end) = build_writer_brief_with_end("任务说明", map_text, None);
        let full = format!("{composed}\n\n---\n合同\n");
        let (updated, delta) = insert_note_at(&full, Some(map_end), &note);
        assert!(delta > 0);
        let idx_map = updated.find("src/beta.rs").unwrap();
        let idx_note = updated.find("这些文件在地图之后改过，先核对再用；其余照用").unwrap();
        let idx_sep = updated.find("\n\n---\n合同").unwrap();
        assert!(idx_map < idx_note && idx_note < idx_sep);

        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn discover_reusable_maps_matches_finished_running_and_ranks_drift() {
        let root = temp_dir("discover-reusable");
        let repo = root.join("repo");
        let other_repo = root.join("other-repo");
        let runs_dir = root.join("runs");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&other_repo).unwrap();
        fs::create_dir_all(&runs_dir).unwrap();

        git_ok(&repo, &["init", "-q"]);
        write_files(
            &repo,
            &[
                "crates/delegate/src/launch.rs",
                "crates/delegate/src/supervise.rs",
                "crates/delegate/src/runs.rs",
                "skills/delegate/references/commands.md",
                "docs/other.md",
            ],
        );
        git_ok(&repo, &["add", "-A"]);
        git_ok(&repo, &["commit", "-qm", "c1"]);
        let c1 = git_ok(&repo, &["rev-parse", "HEAD"]);

        // Advance HEAD on launch.rs so c1 has drift on overlapping path.
        fs::write(repo.join("crates/delegate/src/launch.rs"), "// updated v2\n").unwrap();
        git_ok(&repo, &["commit", "-qam", "c2 touch launch"]);
        let c2 = git_ok(&repo, &["rev-parse", "HEAD"]);

        let repo_key = crate::launch::repo_key(&repo);
        let now_ep = crate::common::epoch();

        // 1. Finished scout at c1 (drifted on overlapping launch.rs)
        let r_drifted = runs_dir.join("20261130-100000-scout-drifted");
        fs::create_dir_all(&r_drifted).unwrap();
        crate::common::write_json(
            r_drifted.join("meta.json"),
            &json!({
                "run": "20261130-100000-scout-drifted",
                "mode": "read-only",
                "tier": "scout",
                "repoKey": repo_key,
                "top": repo,
                "startedEpoch": now_ep - 600.0,
                "startedNs": 1000u64,
                "base": {"head": c1},
            }),
        )
        .unwrap();
        fs::write(
            r_drifted.join("result.md"),
            "重点文件：`crates/delegate/src/launch.rs` 和 `crates/delegate/src/supervise.rs`。\n",
        )
        .unwrap();
        fs::write(r_drifted.join("exit_code"), "0\n").unwrap();
        crate::common::write_json(r_drifted.join("summary.json"), &json!({"state": "answered"}))
            .unwrap();

        // 2. Finished scout at c2 (same HEAD, exact overlap on launch.rs)
        let r_same_head = runs_dir.join("20261130-101000-scout-same-head");
        fs::create_dir_all(&r_same_head).unwrap();
        crate::common::write_json(
            r_same_head.join("meta.json"),
            &json!({
                "run": "20261130-101000-scout-same-head",
                "mode": "read-only",
                "tier": "scout",
                "repoKey": repo_key,
                "top": repo,
                "startedEpoch": now_ep - 300.0,
                "startedNs": 2000u64,
                "base": {"head": c2},
            }),
        )
        .unwrap();
        fs::write(
            r_same_head.join("result.md"),
            "请看 `crates/delegate/src/launch.rs`。\n",
        )
        .unwrap();
        fs::write(r_same_head.join("exit_code"), "0\n").unwrap();
        crate::common::write_json(
            r_same_head.join("summary.json"),
            &json!({"state": "answered"}),
        )
        .unwrap();

        // 3. Active running 探路-* run overlapping on launch.rs + supervise.rs
        let r_running = runs_dir.join("20261130-102000-探路-shared");
        fs::create_dir_all(&r_running).unwrap();
        crate::common::write_json(
            r_running.join("meta.json"),
            &json!({
                "run": "20261130-102000-探路-shared",
                "mode": "read-only",
                "tier": "scout",
                "scoutForWrite": true,
                "repoKey": repo_key,
                "top": repo,
                "startedEpoch": now_ep - 10.0,
                "startedNs": 3000u64,
            }),
        )
        .unwrap();
        fs::write(
            r_running.join("supervisor.pid"),
            format!("{}\n", std::process::id()),
        )
        .unwrap();
        fs::write(
            r_running.join("raw-brief.md"),
            "修改 `crates/delegate/src/launch.rs` 和 `crates/delegate/src/supervise.rs`\n",
        )
        .unwrap();

        // 4. Expired (> 6h) scout -> must be ignored
        let r_old = runs_dir.join("20261130-010000-scout-expired");
        fs::create_dir_all(&r_old).unwrap();
        crate::common::write_json(
            r_old.join("meta.json"),
            &json!({
                "run": "20261130-010000-scout-expired",
                "mode": "read-only",
                "tier": "scout",
                "repoKey": repo_key,
                "top": repo,
                "startedEpoch": now_ep - (REUSABLE_MAP_WINDOW_SECS as f64 + 120.0),
                "startedNs": 500u64,
                "base": {"head": c2},
            }),
        )
        .unwrap();
        fs::write(
            r_old.join("result.md"),
            "改 `crates/delegate/src/launch.rs` 和 `crates/delegate/src/supervise.rs`\n",
        )
        .unwrap();
        fs::write(r_old.join("exit_code"), "0\n").unwrap();
        crate::common::write_json(r_old.join("summary.json"), &json!({"state": "answered"}))
            .unwrap();

        // 5. Other-repo scout -> must be ignored
        let r_other = runs_dir.join("20261130-102500-scout-other-repo");
        fs::create_dir_all(&r_other).unwrap();
        crate::common::write_json(
            r_other.join("meta.json"),
            &json!({
                "run": "20261130-102500-scout-other-repo",
                "mode": "read-only",
                "tier": "scout",
                "repoKey": other_repo.to_string_lossy(),
                "top": other_repo,
                "startedEpoch": now_ep - 60.0,
                "startedNs": 4000u64,
                "base": {"head": c2},
            }),
        )
        .unwrap();
        fs::write(
            r_other.join("result.md"),
            "改 `crates/delegate/src/launch.rs` 和 `crates/delegate/src/supervise.rs`\n",
        )
        .unwrap();
        fs::write(r_other.join("exit_code"), "0\n").unwrap();
        crate::common::write_json(r_other.join("summary.json"), &json!({"state": "answered"}))
            .unwrap();

        let all = vec![
            r_drifted.clone(),
            r_same_head.clone(),
            r_running.clone(),
            r_old.clone(),
            r_other.clone(),
        ];

        let brief = "在 `crates/delegate/src/launch.rs` 和 `crates/delegate/src/supervise.rs` 加共享等待。";
        let found = discover_reusable_maps(brief, &repo, &all);
        assert_eq!(found.len(), 2, "must cap at top 2 candidates: {found:?}");
        // Non-drifted running (2 exact overlaps) and same-HEAD finished (1 exact overlap) beat overlap-drifted c1!
        assert_eq!(found[0].run_id, "20261130-102000-探路-shared");
        assert_eq!(found[0].kind, ReusableMapKind::Running);
        assert_eq!(found[1].run_id, "20261130-101000-scout-same-head");
        assert_eq!(
            found[1].kind,
            ReusableMapKind::Finished {
                same_head: true,
                drifted_count: 0,
                overlap_drifted: false,
            }
        );

        let hints = format_reusable_map_hints(&found);
        assert_eq!(
            hints[0],
            "运行中探路：20261130-102000-探路-shared（重叠 2 路径）· 可传 --map 20261130-102000-探路-shared 共享等待同一张地图"
        );
        assert_eq!(
            hints[1],
            "可复用地图：20261130-101000-scout-same-head（重叠 1 路径，同 HEAD）· 下次可传 --map 20261130-101000-scout-same-head 省探路"
        );

        // Single broad directory mention (`crates/delegate/`) without exact file overlap -> NO match.
        let broad_only = discover_reusable_maps(
            "在 `crates/delegate/` 做无关改动",
            &repo,
            std::slice::from_ref(&r_same_head),
        );
        assert!(broad_only.is_empty(), "single directory must not trigger hint: {broad_only:?}");

        // >= 2 module directory overlap without exact file match -> triggers hint.
        let r_two_dirs = runs_dir.join("20261130-103000-review-two-dirs");
        fs::create_dir_all(&r_two_dirs).unwrap();
        crate::common::write_json(
            r_two_dirs.join("meta.json"),
            &json!({
                "run": "20261130-103000-review-two-dirs",
                "mode": "read-only",
                "tier": "review",
                "repoKey": repo_key,
                "top": repo,
                "startedEpoch": now_ep - 100.0,
                "startedNs": 5000u64,
                "base": {"head": c2},
            }),
        )
        .unwrap();
        fs::write(
            r_two_dirs.join("result.md"),
            "检查了 `crates/delegate/src/runs.rs` 和 `skills/delegate/references/commands.md`。\n",
        )
        .unwrap();
        fs::write(r_two_dirs.join("exit_code"), "0\n").unwrap();
        crate::common::write_json(
            r_two_dirs.join("summary.json"),
            &json!({"state": "delivered"}),
        )
        .unwrap();

        let two_dir_brief = "修改 `crates/delegate/src/other_new.rs` 并更新 `skills/delegate/references/other.md`。";
        let two_dir_hits = discover_reusable_maps(two_dir_brief, &repo, &[r_two_dirs]);
        assert_eq!(two_dir_hits.len(), 1, "2-dir overlap must match: {two_dir_hits:?}");
        assert_eq!(two_dir_hits[0].exact_overlap, 0);
        assert_eq!(two_dir_hits[0].dir_overlap, 2);
        assert_eq!(two_dir_hits[0].overlap_count, 2);

        // Drifted-only candidate formats `漂移 M 文件`.
        let drifted_only = discover_reusable_maps(brief, &repo, &[r_drifted]);
        assert_eq!(drifted_only.len(), 1);
        let drifted_hints = format_reusable_map_hints(&drifted_only);
        assert!(
            drifted_hints[0].contains("漂移 1 文件"),
            "{:?}",
            drifted_hints
        );

        let _ = fs::remove_dir_all(&root);
    }
}
