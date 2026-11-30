use crate::common::*;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;

fn git_index(top: &Path, args: &[String], index: &Path) -> Res<Vec<u8>> {
    let o = git_command()
        .arg("-C")
        .arg(top)
        .args(args)
        .env("GIT_INDEX_FILE", index)
        .output()
        .map_err(|e| e.to_string())?;
    if !o.status.success() {
        return Err(String::from_utf8_lossy(&o.stderr).into());
    }
    Ok(o.stdout)
}
fn zstrings(data: &[u8]) -> Vec<String> {
    data.split(|x| *x == 0)
        .filter(|x| !x.is_empty())
        .map(|x| String::from_utf8_lossy(x).to_string())
        .collect()
}
fn preserve_times(src: &Path, dst: &Path) {
    use std::os::unix::ffi::OsStrExt;
    if let Ok(m) = fs::metadata(src) {
        let a = libc::timespec {
            tv_sec: m.atime(),
            tv_nsec: m.atime_nsec(),
        };
        let b = libc::timespec {
            tv_sec: m.mtime(),
            tv_nsec: m.mtime_nsec(),
        };
        if let Ok(c) = std::ffi::CString::new(dst.as_os_str().as_bytes()) {
            unsafe {
                libc::utimensat(libc::AT_FDCWD, c.as_ptr(), [a, b].as_ptr(), 0);
            }
        }
    }
}
pub fn snapshot(top: &Path, scratch: &Path, exclude: &[String]) -> Option<Value> {
    let index = scratch.join(format!(".snapshot-index-{}", std::process::id()));
    let result = (|| -> Res<Value> {
        let real = git_text(top, &["rev-parse", "--git-path", "index"])?;
        let real = top.join(real);
        if real.is_file() {
            fs::copy(&real, &index).map_err(|e| e.to_string())?;
            preserve_times(&real, &index);
        }
        let limit = setting("SNAPSHOT_MAX_BYTES", "2097152")
            .parse::<u64>()
            .unwrap_or(2097152);
        let mut large = serde_json::Map::new();
        for name in zstrings(&git(
            top,
            &["ls-files", "-z", "--others", "--exclude-standard"],
        )?) {
            let p = top.join(&name);
            if let Ok(info) = fs::symlink_metadata(&p) {
                if info.is_file() && info.len() > limit {
                    large.insert(
                        name,
                        json!([info.len(), info.mtime_nsec() + info.mtime() * 1_000_000_000]),
                    );
                }
            }
        }
        let present: Vec<String> = exclude
            .iter()
            .filter(|x| top.join(x).exists() || top.join(x).is_symlink())
            .cloned()
            .collect();
        let mut ignored = BTreeSet::new();
        if !present.is_empty() {
            let mut child = git_command()
                .arg("-C")
                .arg(top)
                .args(["check-ignore", "-z", "--stdin"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .map_err(|e| e.to_string())?;
            child
                .stdin
                .take()
                .unwrap()
                .write_all(present.join("\0").as_bytes())
                .map_err(|e| e.to_string())?;
            ignored.extend(zstrings(
                &child.wait_with_output().map_err(|e| e.to_string())?.stdout,
            ));
        }
        let mut skip: BTreeSet<String> = large.keys().cloned().collect();
        skip.extend(present.into_iter().filter(|x| !ignored.contains(x)));
        let mut args = vec!["add".into(), "-A".into(), "--".into(), ".".into()];
        for name in skip {
            args.push(format!(":(exclude,literal){name}"));
        }
        git_index(top, &args, &index)?;
        let tree = String::from_utf8_lossy(&git_index(top, &["write-tree".into()], &index)?)
            .trim()
            .to_string();
        let submodules = submodule_fingerprints(top, exclude);
        let mut out = json!({"tree":tree,"large":large,"submodules":submodules.as_ref().cloned().unwrap_or_default()});
        if let Err(error) = submodules {
            out["snapshotError"] = json!(error);
        }
        Ok(out)
    })();
    let _ = fs::remove_file(index);
    result.ok()
}
/// Full repository evidence for reuse; metadata for out-of-tree content cannot prove equality.
pub fn repository_snapshot(top: &Path, scratch: &Path) -> Option<Value> {
    repository_snapshot_excluding(top, scratch, &[])
}
pub fn managed_paths(meta: &Value) -> Vec<String> {
    let mut paths = ["copy", "link"]
        .iter()
        .flat_map(|key| {
            meta["worktree"]["config"][key]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_string)
        })
        .collect::<Vec<_>>();
    paths.sort();
    paths.dedup();
    paths
}
pub fn under_path(path: &str, root: &str) -> bool {
    let root = root.trim_end_matches('/');
    path == root
        || path
            .strip_prefix(root)
            .is_some_and(|rest| rest.starts_with('/'))
}
pub fn repository_snapshot_excluding(
    top: &Path,
    scratch: &Path,
    exclude: &[String],
) -> Option<Value> {
    let mut snap = snapshot(top, scratch, exclude)?;
    // Remove managed entries from both sides of the evidence comparison, including gitlinks.
    if !exclude.is_empty() {
        let index = scratch.join(format!(".evidence-index-{}", std::process::id()));
        let result = (|| -> Res<String> {
            git_index(top, &["read-tree".into(), s(&snap, "tree").into()], &index)?;
            let mut args = vec![
                "--literal-pathspecs".into(),
                "rm".into(),
                "-r".into(),
                "-f".into(),
                "--cached".into(),
                "--ignore-unmatch".into(),
                "--".into(),
            ];
            args.extend(exclude.iter().cloned());
            git_index(top, &args, &index)?;
            Ok(
                String::from_utf8_lossy(&git_index(top, &["write-tree".into()], &index)?)
                    .trim()
                    .into(),
            )
        })();
        let _ = fs::remove_file(index);
        snap["tree"] = json!(result.ok()?);
        snap["excluded"] = json!(exclude);
        if let Some(large) = snap["large"].as_object_mut() {
            large.retain(|path, _| !exclude.iter().any(|root| under_path(path, root)));
        }
    }
    let entries = git(top, &["ls-tree", "-r", "-z", s(&snap, "tree")]).ok()?;
    let flags = git(top, &["ls-files", "-v", "-z"]).ok()?;
    let mut excluded = exclude.to_vec();
    let submodules_complete = zstrings(&entries)
        .iter()
        .filter(|entry| entry.starts_with("160000 "))
        .all(|entry| {
            let Some((_, path)) = entry.split_once('\t') else {
                return false;
            };
            if !b(&snap["submodules"][path], "clean") {
                if uninitialized_reference(top, path, s(&snap, "tree")) {
                    excluded.push(path.to_string());
                    return true;
                }
                return false;
            }
            let checkout = top.join(path);
            let Some(nested) = repository_snapshot(&checkout, scratch) else {
                return false;
            };
            b(&nested, "complete")
                && git_text(&checkout, &["rev-parse", "HEAD^{tree}"])
                    .is_ok_and(|head| head == s(&nested, "tree"))
        });
    excluded.sort();
    excluded.dedup();
    if !excluded.is_empty() {
        snap["excluded"] = json!(excluded);
    }
    let reason = if !snap["snapshotError"].is_null() {
        Some("submodule snapshot failed")
    } else if zstrings(&flags).iter().any(|entry| {
        if entry.starts_with("S ") && exclude.iter().any(|root| under_path(&entry[2..], root)) {
            return false;
        }
        entry
            .as_bytes()
            .first()
            .is_some_and(|flag| flag.is_ascii_lowercase() || *flag == b'S')
    }) {
        Some("index assume-unchanged or skip-worktree flags prevent complete repository evidence")
    } else if snap["large"]
        .as_object()
        .is_none_or(|large| !large.is_empty())
    {
        Some("large untracked files are outside the repository tree")
    } else if !submodules_complete {
        Some("dirty or unavailable submodules are outside the repository tree")
    } else {
        None
    };
    snap["complete"] = json!(reason.is_none());
    if let Some(reason) = reason {
        snap["incompleteReason"] = json!(reason);
    }
    Some(snap)
}
fn uninitialized_reference(top: &Path, path: &str, tree: &str) -> bool {
    let checkout = top.join(path);
    let empty = match fs::symlink_metadata(&checkout) {
        Ok(info) if info.is_dir() && !info.file_type().is_symlink() => {
            fs::read_dir(&checkout).is_ok_and(|mut entries| entries.next().is_none())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        _ => false,
    };
    // Keep the gitlink in the evidence tree so pointer changes still invalidate reuse.
    empty
        && gitlink(top, "HEAD", path).is_ok_and(|head| {
            head.is_some() && gitlink(top, tree, path).is_ok_and(|current| head == current)
        })
}
fn submodule_fingerprints(top: &Path, exclude: &[String]) -> Res<BTreeMap<String, Value>> {
    let mut prints = BTreeMap::new();
    for entry in zstrings(&git(top, &["ls-files", "-s", "-z"])?) {
        if !entry.starts_with("160000 ") {
            continue;
        }
        let Some((_, path)) = entry.split_once('\t') else {
            continue;
        };
        let checkout = top.join(path);
        if exclude.iter().any(|x| under_path(path, x))
            || checkout.is_symlink()
            || !checkout.join(".git").exists()
        {
            continue;
        }
        let head_bytes = git(&checkout, &["rev-parse", "HEAD"])?;
        let head = String::from_utf8_lossy(&head_bytes).trim_end().to_string();
        let diff = git(&checkout, &["diff", "--binary", "HEAD"])?;
        let untracked = git(
            &checkout,
            &["ls-files", "-z", "--others", "--exclude-standard"],
        )?;
        let mut digest = sha1_smol::Sha1::new();
        digest.update(&head_bytes);
        digest.update(&diff);
        digest.update(&untracked);
        for name in zstrings(&untracked) {
            if let Ok(m) = fs::metadata(checkout.join(&name)) {
                digest.update(
                    format!("{}:{}", m.len(), m.mtime() * 1_000_000_000 + m.mtime_nsec())
                        .as_bytes(),
                );
            }
        }
        prints.insert(path.to_string(), json!({"fingerprint":digest.digest().to_string(),"head":head,"clean":diff.is_empty() && untracked.is_empty()}));
    }
    Ok(prints)
}
pub(crate) fn gitlink(top: &Path, tree: &str, path: &str) -> Res<Option<String>> {
    let entry = git(top, &["ls-tree", "-z", tree, "--", path])?;
    let text = String::from_utf8_lossy(&entry);
    let Some((attrs, name)) = text.trim_end_matches('\0').split_once('\t') else {
        return Ok(None);
    };
    if name != path {
        return Ok(None);
    }
    let fields: Vec<_> = attrs.split_whitespace().collect();
    Ok(
        (fields.len() == 3 && fields[0] == "160000" && fields[1] == "commit")
            .then(|| fields[2].to_string()),
    )
}
fn parse_numstat_z(data: &[u8]) -> BTreeMap<String, (Value, Value)> {
    let tokens = zstrings(data);
    let mut counts = BTreeMap::new();
    let mut i = 0;
    while i < tokens.len() {
        let parts: Vec<_> = tokens[i].splitn(3, '\t').collect();
        i += 1;
        if parts.len() != 3 {
            continue;
        }
        let stats = if parts[0] == "-" {
            (Value::Null, Value::Null)
        } else {
            (
                json!(parts[0].parse::<i64>().unwrap_or(0)),
                json!(parts[1].parse::<i64>().unwrap_or(0)),
            )
        };
        let path = if parts[2].is_empty() {
            // With `-M -C`, git emits `added\tdeleted\t\0old_path\0new_path\0`.
            if i + 1 < tokens.len() {
                let new_path = tokens[i + 1].clone();
                i += 2;
                new_path
            } else {
                break;
            }
        } else {
            parts[2].to_string()
        };
        counts.insert(path, stats);
    }
    counts
}

fn parse_name_status_z(
    data: &[u8],
    counts: &BTreeMap<String, (Value, Value)>,
) -> Vec<Value> {
    let tokens = zstrings(data);
    let mut changes = vec![];
    let mut i = 0;
    while i < tokens.len() {
        let status_raw = &tokens[i];
        i += 1;
        let code = status_raw.chars().next().unwrap_or('M');
        if matches!(code, 'R' | 'C') {
            if i + 1 >= tokens.len() {
                break;
            }
            let old_path = tokens[i].clone();
            let new_path = tokens[i + 1].clone();
            i += 2;
            let (added, deleted) = counts
                .get(&new_path)
                .cloned()
                .unwrap_or((Value::Null, Value::Null));
            let mut entry = json!({
                "path": new_path,
                "from": old_path,
                "status": code.to_string(),
                "added": added,
                "deleted": deleted,
            });
            if let Ok(sim) = status_raw[1..].parse::<u32>() {
                entry["similarity"] = json!(sim);
            }
            changes.push(entry);
        } else {
            if i >= tokens.len() {
                break;
            }
            let path = tokens[i].clone();
            i += 1;
            let (added, deleted) = counts
                .get(&path)
                .cloned()
                .unwrap_or((Value::Null, Value::Null));
            changes.push(json!({
                "path": path,
                "status": code.to_string(),
                "added": added,
                "deleted": deleted,
            }));
        }
    }
    changes
}

fn tree_changes_inner(
    top: &Path,
    before: &Value,
    after: &Value,
    worktree: bool,
    detect_renames: bool,
) -> Res<Vec<Value>> {
    let a = s(before, "tree");
    let b = s(after, "tree");
    let num = if detect_renames {
        git(top, &["diff", "--numstat", "-z", "-M", "-C", "-l0", a, b])?
    } else {
        git(top, &["diff", "--numstat", "-z", "--no-renames", a, b])?
    };
    let counts = parse_numstat_z(&num);
    let name_bytes = if detect_renames {
        git(top, &["diff", "--name-status", "-z", "-M", "-C", "-l0", a, b])?
    } else {
        git(top, &["diff", "--name-status", "-z", "--no-renames", a, b])?
    };
    let mut changes = parse_name_status_z(&name_bytes, &counts);
    let listed: BTreeSet<_> = changes.iter().map(|x| s(x, "path").to_string()).collect();
    for (kind, flag) in [("large", "large"), ("submodules", "submodule")] {
        let old = before.get(kind).and_then(Value::as_object);
        let new = after.get(kind).and_then(Value::as_object);
        let mut keys = BTreeSet::new();
        if let Some(m) = old {
            keys.extend(m.keys().cloned());
        }
        if let Some(m) = new {
            keys.extend(m.keys().cloned());
        }
        for path in keys {
            let x = old.and_then(|m| m.get(&path));
            let y = new.and_then(|m| m.get(&path));
            if kind == "submodules"
                && worktree
                && x.is_none()
                && y.is_some_and(|v| crate::common::b(v, "clean"))
                && gitlink(top, b, &path)?.as_deref() == y.map(|v| s(v, "head"))
            {
                continue;
            }
            if x != y && (kind == "large" || !listed.contains(&path)) {
                let status = if x.is_none() {
                    "A"
                } else if y.is_none() {
                    "D"
                } else {
                    "M"
                };
                let mut c = json!({"path":path,"status":status,"added":null,"deleted":null});
                c[flag] = json!(true);
                changes.push(c);
            }
        }
    }
    changes.sort_by(|a, b| s(a, "path").cmp(s(b, "path")));
    Ok(changes)
}

pub fn tree_changes(top: &Path, before: &Value, after: &Value, worktree: bool) -> Res<Vec<Value>> {
    tree_changes_inner(top, before, after, worktree, false)
}

/// Tree change summary with `-M -C` rename/copy detection enabled (for display stats in status/card).
/// Do NOT use for apply/conflict/protect path checks, which require `--no-renames` (`tree_changes`).
pub fn tree_changes_with_renames(
    top: &Path,
    before: &Value,
    after: &Value,
    worktree: bool,
) -> Res<Vec<Value>> {
    tree_changes_inner(top, before, after, worktree, true)
}

pub fn summarize_change_totals(changes: &[Value], after_tree: Option<&str>) -> Value {
    let renamed = changes
        .iter()
        .filter(|x| matches!(s(x, "status"), "R" | "C"))
        .count();
    let mut totals = json!({
        "files": changes.len(),
        "added": changes.iter().map(|x| n(x, "added")).sum::<i64>(),
        "deleted": changes.iter().map(|x| n(x, "deleted")).sum::<i64>(),
    });
    if renamed > 0 {
        totals["renamed"] = json!(renamed);
    }
    if let Some(after) = after_tree {
        totals["after"] = json!(after);
    }
    totals
}
pub struct NetBase {
    pub commit: String,
    pub tree: String,
    pub rebased: bool,
}

pub fn worktree_base_commit(run: &Path, meta: &Value) -> Option<String> {
    let direct = read(run.join("worktree-base-commit")).trim().to_string();
    if !direct.is_empty() {
        return Some(direct);
    }
    let wt_path = s(&meta["worktree"], "path");
    if wt_path.is_empty() {
        return None;
    }
    let mut parent = s(meta, "parent").to_string();
    let mut visited = BTreeSet::new();
    while !parent.is_empty() && visited.insert(parent.clone()) {
        let Some(parent_dir) = run.parent().map(|p| p.join(&parent)) else {
            break;
        };
        let parent_meta = json(parent_dir.join("meta.json"));
        if s(&parent_meta["worktree"], "path") != wt_path {
            break;
        }
        let commit = read(parent_dir.join("worktree-base-commit"))
            .trim()
            .to_string();
        if !commit.is_empty() {
            return Some(commit);
        }
        parent = s(&parent_meta, "parent").to_string();
    }
    None
}

fn default_branch_commits(source: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let push = |out: &mut Vec<String>, rev: &str| {
        if let Ok(sha) = git_text(source, &["rev-parse", "-q", "--verify", &format!("{rev}^{{commit}}")]) {
            if !sha.is_empty() && !out.contains(&sha) {
                out.push(sha);
            }
        }
    };
    if let Ok(sym) = git_text(source, &["symbolic-ref", "-q", "refs/remotes/origin/HEAD"]) {
        if let Some(branch) = sym.strip_prefix("refs/remotes/origin/") {
            push(&mut out, &format!("refs/heads/{branch}"));
            push(&mut out, &format!("refs/remotes/origin/{branch}"));
        }
    }
    if out.is_empty() {
        for branch in ["main", "master"] {
            push(&mut out, &format!("refs/heads/{branch}"));
            push(&mut out, &format!("refs/remotes/origin/{branch}"));
            if !out.is_empty() {
                break;
            }
        }
    }
    push(&mut out, "HEAD");
    out
}

fn is_ancestor(repo: &Path, ancestor: &str, descendant: &str) -> bool {
    git_command()
        .arg("-C")
        .arg(repo)
        .args(["merge-base", "--is-ancestor", ancestor, descendant])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

pub fn resolve_net_base(run: &Path, meta: &Value) -> Option<NetBase> {
    if !meta["worktree"].is_object() {
        return None;
    }
    let wt = Path::new(s(&meta["worktree"], "path"));
    let source = Path::new(s(&meta["worktree"], "source"));
    if !wt.is_dir() || !source.is_dir() {
        return None;
    }
    let wt_head = git_text(wt, &["rev-parse", "-q", "--verify", "HEAD^{commit}"]).ok()?;
    if wt_head.is_empty() {
        return None;
    }
    let mut best: Option<String> = None;
    for candidate in default_branch_commits(source) {
        let Ok(mb) = git_text(wt, &["merge-base", &wt_head, &candidate]) else {
            continue;
        };
        if mb.is_empty() {
            continue;
        }
        match &best {
            None => best = Some(mb),
            Some(current) if *current != mb && is_ancestor(wt, current, &mb) => {
                best = Some(mb);
            }
            _ => {}
        }
    }
    let commit = best?;
    let tree = git_text(
        wt,
        &["rev-parse", "-q", "--verify", &format!("{commit}^{{tree}}")],
    )
    .ok()?;
    if tree.is_empty() {
        return None;
    }
    let rebased = worktree_base_commit(run, meta).is_some_and(|c0| {
        git_text(wt, &["cat-file", "-t", &c0]).ok().as_deref() == Some("commit")
            && !is_ancestor(wt, &commit, &c0)
    });
    Some(NetBase {
        commit,
        tree,
        rebased,
    })
}

pub fn net_base_tree(top: &Path, meta: &Value) -> Option<String> {
    if !b(meta, "netBaseRebased") {
        return None;
    }
    let commit = s(meta, "netBase");
    if !commit.is_empty() && top.is_dir() {
        if let Ok(tree) = git_text(
            top,
            &["rev-parse", "-q", "--verify", &format!("{commit}^{{tree}}")],
        ) {
            if !tree.is_empty() {
                return Some(tree);
            }
        }
    }
    let cached = s(meta, "netBaseTree");
    (!cached.is_empty()).then(|| cached.to_string())
}

pub fn record(meta: &mut Value, run: &Path) -> Option<(Vec<Value>, Value)> {
    let base = meta.get("base")?.clone();
    if base.is_null() {
        return None;
    }
    let top = PathBuf::from(s(meta, "top"));
    let excludes = meta["snapshotExclude"]
        .as_array()
        .map(|v| {
            v.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let after = snapshot(&top, run, &excludes)?;
    let nb = resolve_net_base(run, meta);
    let mut effective_base = base.clone();
    if let Some(nb) = &nb {
        let parent_meta = (!s(meta, "parent").is_empty())
            .then(|| run.parent().map(|p| json(p.join(s(meta, "parent")).join("meta.json"))))
            .flatten();
        let prev_commit = parent_meta
            .as_ref()
            .map(|p| s(p, "netBase").to_string())
            .unwrap_or_default();
        let prev_rebased = parent_meta
            .as_ref()
            .is_some_and(|p| b(p, "netBaseRebased"));
        let advanced = nb.rebased && (!prev_rebased || prev_commit != nb.commit);
        let mut meta_changed = false;
        if s(meta, "netBase") != nb.commit {
            meta["netBase"] = json!(nb.commit);
            meta_changed = true;
        }
        if nb.rebased {
            if s(meta, "netBaseTree") != nb.tree {
                meta["netBaseTree"] = json!(nb.tree);
                meta_changed = true;
            }
            if !b(meta, "netBaseRebased") {
                meta["netBaseRebased"] = json!(true);
                meta_changed = true;
            }
            if advanced && !b(meta, "netBaseAdvanced") {
                meta["netBaseAdvanced"] = json!(true);
                meta_changed = true;
            }
        }
        if meta_changed {
            let _ = write_meta_preserving_caller(run, meta);
        }
        crate::refs::pin_slot(run, meta, "net-base", &nb.commit);
        if advanced {
            effective_base = json!({"tree": nb.tree, "large": {}, "submodules": {}});
        }
    }
    let changes = tree_changes(&top, &effective_base, &after, meta["worktree"].is_object()).ok()?;
    let mut recorded = json!({"base":s(&effective_base,"tree"),"after":s(&after,"tree"),"top":top,"afterLarge":after["large"],"changes":changes});
    if !s(meta, "netBase").is_empty() {
        recorded["netBase"] = meta["netBase"].clone();
    }
    write_json(run.join("changes.json"), &recorded).ok()?;
    crate::refs::pin_slot(run, meta, "after", s(&after, "tree"));
    let patch = git(
        &top,
        &[
            "diff",
            "--binary",
            "--no-renames",
            s(&effective_base, "tree"),
            s(&after, "tree"),
        ],
    )
    .ok()?;
    write(run.join("changes.patch"), patch).ok()?;
    let stat_changes = tree_changes_with_renames(
        &top,
        &effective_base,
        &after,
        meta["worktree"].is_object(),
    )
    .unwrap_or_else(|_| changes.clone());
    let totals = summarize_change_totals(&stat_changes, Some(s(&after, "tree")));
    Some((changes, totals))
}

fn shape_limit() -> usize {
    setting("SHAPE_LIMIT", "5")
        .parse::<usize>()
        .unwrap_or(5)
        .clamp(1, 20)
}

fn config_path(path: &str) -> bool {
    const NAMES: &[&str] = &[
        "package.json",
        "pnpm-lock.yaml",
        "package-lock.json",
        "yarn.lock",
        "pyproject.toml",
        "uv.lock",
        "go.mod",
        "go.sum",
        "Cargo.toml",
        "Cargo.lock",
        "Makefile",
        "GNUmakefile",
    ];
    let name = path.rsplit('/').next().unwrap_or(path);
    NAMES.contains(&name)
        || (name.starts_with("requirements") && name.ends_with(".txt"))
        || name.starts_with("Dockerfile")
        || (name.starts_with("docker-compose")
            && (name.ends_with(".yml") || name.ends_with(".yaml")))
        || path.starts_with(".github/workflows/")
}

fn area(path: &str) -> String {
    let mut parts = path.split('/');
    let first = parts.next().unwrap_or("");
    let second = parts.next();
    if first.is_empty() || second.is_none() {
        ".".into()
    } else if parts.next().is_none() {
        first.into()
    } else {
        format!("{first}/{}", second.unwrap_or_default())
    }
}

fn trimmed(items: &[Value], limit: usize) -> (Value, usize) {
    (
        json!(items.iter().take(limit).collect::<Vec<_>>()),
        items.len().saturating_sub(limit),
    )
}

pub fn shape(meta: &Value, run: &Path, changes: &[Value]) -> Res<Option<Value>> {
    if s(meta, "mode") != "write" || changes.is_empty() {
        return Ok(None);
    }
    let rec = json(run.join("changes.json"));
    let top = Path::new(s(&rec, "top"));
    let after = s(&rec, "after");
    let mut dirs = BTreeMap::<String, (i64, i64)>::new();
    let mut largest = Vec::<(String, usize)>::new();
    let mut config = Vec::<String>::new();
    let mut removed = Vec::<String>::new();
    for change in changes {
        let path = s(change, "path");
        let entry = dirs.entry(area(path)).or_default();
        entry.0 += n(change, "added");
        entry.1 += n(change, "deleted");
        if config_path(path) {
            config.push(path.into());
        }
        if s(change, "status") == "D" {
            removed.push(path.into());
        } else if !b(change, "large") && !b(change, "submodule") {
            let ls = git(top, &["ls-tree", "-z", after, "--", path])?;
            if let Some(row) = ls
                .split(|byte| *byte == 0)
                .next()
                .filter(|row| !row.is_empty())
            {
                let row = String::from_utf8_lossy(row);
                if let Some((attrs, _)) = row.split_once('\t') {
                    let fields = attrs.split_whitespace().collect::<Vec<_>>();
                    if fields.len() == 3 && fields[1] == "blob" && fields[0] != "120000" {
                        let bytes = git(top, &["cat-file", "blob", fields[2]])?;
                        if !bytes.contains(&0) {
                            let lines = bytes.iter().filter(|b| **b == b'\n').count()
                                + usize::from(!bytes.is_empty() && !bytes.ends_with(b"\n"));
                            largest.push((path.into(), lines));
                        }
                    }
                }
            }
        }
    }
    let mut dirs = dirs
        .into_iter()
        .map(|(path, (added, deleted))| json!({"path":path,"added":added,"deleted":deleted}))
        .collect::<Vec<_>>();
    dirs.sort_by(|a, b| {
        (n(b, "added") + n(b, "deleted"))
            .cmp(&(n(a, "added") + n(a, "deleted")))
            .then_with(|| s(a, "path").cmp(s(b, "path")))
    });
    largest.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let largest = largest
        .into_iter()
        .map(|(path, lines)| json!({"path":path,"lines":lines}))
        .collect::<Vec<_>>();
    let limit = shape_limit();
    let (dirs, dirs_more) = trimmed(&dirs, limit);
    let (largest, largest_more) = trimmed(&largest, limit);
    let config = config
        .into_iter()
        .map(|path| json!(path))
        .collect::<Vec<_>>();
    let removed = removed
        .into_iter()
        .map(|path| json!(path))
        .collect::<Vec<_>>();
    let (config, config_more) = trimmed(&config, limit);
    let (removed, removed_more) = trimmed(&removed, limit);
    let mut out = json!({"dirs":dirs,"largest":largest,"config":config,"removed":removed});
    for (key, more) in [
        ("dirsMore", dirs_more),
        ("largestMore", largest_more),
        ("configMore", config_more),
        ("removedMore", removed_more),
    ] {
        if more > 0 {
            out[key] = json!(more);
        }
    }
    Ok(Some(out))
}

fn print_shape_list(label: &str, items: &[Value], more: i64, render: impl Fn(&Value) -> String) {
    if items.is_empty() && more == 0 {
        return;
    }
    let mut parts = items.iter().map(render).collect::<Vec<_>>();
    if more > 0 {
        parts.push(format!("+{more} more"));
    }
    println!(" {label}: {}", parts.join(", "));
}

pub fn print_shape(run: &Path) {
    let sum = json(run.join("summary.json"));
    let shape = &sum["shape"];
    if !shape.is_object() {
        return;
    }
    println!("===== shape =====");
    for (key, label, more) in [
        ("dirs", "areas", "dirsMore"),
        ("largest", "largest after", "largestMore"),
    ] {
        if let Some(items) = shape[key].as_array() {
            print_shape_list(label, items, n(shape, more), |x| {
                if key == "dirs" {
                    format!("{} +{} -{}", s(x, "path"), n(x, "added"), n(x, "deleted"))
                } else {
                    format!("{} ({} lines)", s(x, "path"), n(x, "lines"))
                }
            });
        }
    }
    for (key, label, more) in [
        ("config", "config", "configMore"),
        ("removed", "removed", "removedMore"),
    ] {
        if let Some(items) = shape[key].as_array() {
            print_shape_list(label, items, n(shape, more), |x| {
                x.as_str().unwrap_or("").into()
            });
        }
    }
}
pub fn print_changes(run: &Path) {
    let rec = json(run.join("changes.json"));
    let meta = json(run.join("meta.json"));
    let name = run.file_name().unwrap_or_default().to_string_lossy();
    if rec.is_null() {
        if !s(&json(run.join("summary.json")), "warning").is_empty() {
            println!("\n===== changes: {name}: unknown (the working tree could not be snapshotted) =====");
        } else if s(&meta, "mode") == "write" {
            println!(
                "\n===== changes: {name}: not tracked (not a git repository; see files) ====="
            );
        }
        return;
    }
    let changes = rec["changes"].as_array().cloned().unwrap_or_default();
    if changes.is_empty() {
        if s(&meta, "mode") == "write" {
            println!("\n===== changes: {name}: none =====");
        }
        return;
    }
    let added: i64 = changes.iter().map(|x| n(x, "added")).sum();
    let deleted: i64 = changes.iter().map(|x| n(x, "deleted")).sum();
    let where_ = if meta["worktree"].is_object() {
        format!("; worktree {}", s(&meta["worktree"], "path"))
    } else {
        String::new()
    };
    let plural = if changes.len() == 1 { "" } else { "s" };
    println!(
        "\n===== changes: {name} ({} file{plural}, +{added} -{deleted}{where_}) =====",
        changes.len()
    );
    for c in changes.iter().take(40) {
        let label = if b(c, "large") {
            "large file".into()
        } else if b(c, "submodule") {
            "submodule contents".into()
        } else if c["added"].is_null() {
            "binary".into()
        } else {
            format!("+{} -{}", n(c, "added"), n(c, "deleted"))
        };
        println!(" {} {}  {label}", s(c, "status"), s(c, "path"));
    }
    if changes.len() > 40 {
        println!(
            " ... {} more in {}",
            changes.len() - 40,
            run.join("changes.json").display()
        );
    }
    let mut hint = format!("{} diff {name}", script().display());
    if meta["worktree"].is_object() {
        hint += &format!(
            "; merge into {}: {} apply {name}",
            s(&meta["worktree"], "source"),
            script().display()
        );
    }
    println!("diff: {hint}\n===== end changes: {name} =====");
}
pub fn chain_changes(run: &Path) -> Res<(Value, PathBuf, String, String)> {
    let meta = json(run.join("meta.json"));
    let rec = json(run.join("changes.json"));
    if rec.is_null() {
        return Err(format!("{} has no recorded changes (still running, not a git repository, or before delegate 4.1)",run.file_name().unwrap_or_default().to_string_lossy()));
    }
    let mut top = PathBuf::from(s(&rec, "top"));
    if !top.is_dir() {
        top = PathBuf::from(s(&meta["worktree"], "source"));
    }
    Ok((meta, top, s(&rec, "base").into(), s(&rec, "after").into()))
}

/// Differences from HEAD, not from the initial snapshot (which may itself be dirty).
pub fn uncommitted(meta: &Value) -> Res<Vec<String>> {
    let path = Path::new(s(&meta["worktree"], "path"));
    if !meta["worktree"].is_object() || !path.is_dir() {
        return Ok(vec![]);
    }
    let mut paths = zstrings(&git(path, &["diff", "HEAD", "--name-only", "-z"])?);
    paths.extend(zstrings(&git(
        path,
        &["ls-files", "--others", "--exclude-standard", "-z"],
    )?));
    paths.sort();
    paths.dedup();
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn parse_numstat_and_name_status_z_handles_renames_copies_and_binary() {
        let num = b"1\t2\t\0old/a.rs\0new/a.rs\00\t0\t\0old/b.rs\0new/b.rs\0-\t-\t\0old/img.png\0new/img.png\03\t1\tsrc/main.rs\0";
        let counts = parse_numstat_z(num);
        assert_eq!(counts.get("new/a.rs"), Some(&(json!(1), json!(2))));
        assert_eq!(counts.get("new/b.rs"), Some(&(json!(0), json!(0))));
        assert_eq!(counts.get("new/img.png"), Some(&(Value::Null, Value::Null)));
        assert_eq!(counts.get("src/main.rs"), Some(&(json!(3), json!(1))));

        let ns = b"R095\0old/a.rs\0new/a.rs\0C100\0old/b.rs\0new/b.rs\0R100\0old/img.png\0new/img.png\0M\0src/main.rs\0";
        let parsed = parse_name_status_z(ns, &counts);
        assert_eq!(parsed.len(), 4);
        assert_eq!(parsed[0]["status"], "R");
        assert_eq!(parsed[0]["path"], "new/a.rs");
        assert_eq!(parsed[0]["from"], "old/a.rs");
        assert_eq!(parsed[0]["similarity"], 95);
        assert_eq!(parsed[0]["added"], 1);
        assert_eq!(parsed[0]["deleted"], 2);
        assert_eq!(parsed[1]["status"], "C");
        assert_eq!(parsed[1]["path"], "new/b.rs");
        assert_eq!(parsed[1]["added"], 0);
        assert_eq!(parsed[2]["status"], "R");
        assert!(parsed[2]["added"].is_null());
        assert_eq!(parsed[3]["status"], "M");
        assert_eq!(parsed[3]["added"], 3);
    }

    #[test]
    fn tree_changes_with_renames_counts_directory_move_by_content_diff_only() {
        let dir = std::env::temp_dir().join(format!(
            "delegate-changes-rename-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("agent-v0.4.1.harness")).unwrap();
        let run_git = |args: &[&str]| {
            let st = Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        run_git(&["init", "-q"]);
        let big_body: String = (0..50).map(|i| format!("line {i}\n")).collect();
        fs::write(dir.join("agent-v0.4.1.harness/a.txt"), &big_body).unwrap();
        fs::write(dir.join("agent-v0.4.1.harness/b.txt"), &big_body).unwrap();
        run_git(&["add", "."]);
        run_git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "init",
        ]);
        let before_tree = git_text(&dir, &["rev-parse", "HEAD^{tree}"]).unwrap();

        fs::rename(
            dir.join("agent-v0.4.1.harness"),
            dir.join("agent-v0.4.2.harness"),
        )
        .unwrap();
        let mut edited = big_body.clone();
        edited.push_str("extra line\n");
        fs::write(dir.join("agent-v0.4.2.harness/b.txt"), edited).unwrap();
        run_git(&["add", "-A"]);
        run_git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "rename dir",
        ]);
        let after_tree = git_text(&dir, &["rev-parse", "HEAD^{tree}"]).unwrap();

        let before = json!({"tree": before_tree, "large": {}, "submodules": {}});
        let after = json!({"tree": after_tree, "large": {}, "submodules": {}});

        // Default `tree_changes` keeps `--no-renames` for apply/protect safety.
        let raw = tree_changes(&dir, &before, &after, false).unwrap();
        assert_eq!(raw.len(), 4);

        // `tree_changes_with_renames` counts 2 renamed files with only +1/-0 content diff.
        let with_ren = tree_changes_with_renames(&dir, &before, &after, false).unwrap();
        assert_eq!(with_ren.len(), 2, "{with_ren:?}");
        let totals = summarize_change_totals(&with_ren, Some(&after_tree));
        assert_eq!(totals["files"], 2);
        assert_eq!(totals["added"], 1);
        assert_eq!(totals["deleted"], 0);
        assert_eq!(totals["renamed"], 2);

        let _ = fs::remove_dir_all(&dir);
    }
}
