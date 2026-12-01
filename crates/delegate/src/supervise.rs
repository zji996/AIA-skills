use crate::agents;
use crate::changes;
use crate::common::*;
use crate::lane;
use crate::launch;
use crate::probe;
use crate::runs;
use crate::transient;
use crate::worktree;
use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicI32, Ordering},
    Arc, Mutex, OnceLock,
};
use std::time::Duration;

type Recorded = Option<(Vec<Value>, Value)>;

static EXTRA_STOP_HOLDERS: OnceLock<Mutex<Vec<Arc<AtomicI32>>>> = OnceLock::new();

pub(crate) fn register_stop_holder(h: Arc<AtomicI32>) {
    let list = EXTRA_STOP_HOLDERS.get_or_init(|| Mutex::new(Vec::new()));
    if let Ok(mut guard) = list.lock() {
        guard.push(h);
    }
}

pub(crate) fn unregister_stop_holder(h: &Arc<AtomicI32>) {
    if let Some(list) = EXTRA_STOP_HOLDERS.get() {
        if let Ok(mut guard) = list.lock() {
            guard.retain(|x| !Arc::ptr_eq(x, h));
        }
    }
}

fn kill_extra_stop_holders(runpath: &Path) {
    if let Some(list) = EXTRA_STOP_HOLDERS.get() {
        if let Ok(guard) = list.lock() {
            for h in guard.iter() {
                let pid = h.load(Ordering::SeqCst);
                if pid > 0 {
                    crate::cleanup::record(runpath, pid);
                    kill_group(pid, 5.0);
                }
            }
        }
    }
}

fn evidence(meta: &Value, run: &Path, holder: Arc<AtomicI32>) -> Value {
    let path = run.join("evidence.log");
    let mut result = json!({"exit":null,"timedOut":false,"seconds":0,"tail":"","log":path});
    let execute = || -> Res<(i32, bool, f64)> {
        let ev_cmd = s(meta, "evidenceCommand");
        let _slot = lane::acquire_shell_for_commands("evidence", &[ev_cmd], Some(run), Some(run), |ahead, _| {
            log_event(run, json!({"e":"queue","role":"evidence","ahead":ahead}));
        })?;
        if lane::stopped() {
            return Err("stopped while queued for the heavy lane".into());
        }
        let mut log = File::create(&path).map_err(|e| e.to_string())?;
        let started = epoch();
        let outcome = run_shell(
            (s(meta, "evidenceCommand"), "evidence"),
            Path::new(s(meta, "workdir")),
            run,
            &meta["env"],
            Some(meta["evidenceTimeoutSeconds"].as_f64().unwrap_or(1800.0)),
            &mut log,
            Some(&holder),
        );
        let elapsed = epoch() - started;
        outcome.map(|(code, timed)| (code, timed, elapsed))
    };
    match execute() {
        Ok((code, timed, elapsed)) => {
            result["exit"] = json!(code);
            result["timedOut"] = json!(timed);
            // Milliseconds: serde_json does not round-trip every f64, so meta and --json could differ.
            result["seconds"] = json!((elapsed * 1000.0).round() / 1000.0);
            result["tail"] = json!(read(&path)
                .chars()
                .rev()
                .take(1500)
                .collect::<String>()
                .chars()
                .rev()
                .collect::<String>()
                .trim());
        }
        Err(error) => {
            result["tail"] = json!(error);
        }
    }
    result
}

pub fn log_event(run: &Path, mut event: Value) {
    event["at"] = json!(iso());
    let _ = append(run.join("events.jsonl"), &format!("{event}\n"));
}
fn attempts_raw(
    meta: &Value,
    run: &Path,
    first: i64,
    holder: Arc<AtomicI32>,
    grace: Arc<std::sync::Mutex<Option<f64>>>,
) -> (String, String, i64) {
    let (mut verdict, mut answer, mut attempt) = ("failed".to_string(), String::new(), first - 1);
    for current in first..first + n(meta, "retries") + 1 {
        attempt = current;
        if lane::stopped() {
            verdict = "stopped".into();
            break;
        }
        match agents::run_agent(meta, run, attempt, holder.clone(), grace.clone()) {
            Ok((v, a)) => {
                verdict = v;
                answer = a;
            }
            Err(e) => {
                verdict = "failed".into();
                let _ = append(run.join("stderr.log"), &format!("supervisor error: {e}\n"));
                break;
            }
        }
        if verdict != "malformed" || attempt >= first + n(meta, "retries") {
            break;
        }
        log_event(run, json!({"e":"rerun","reason":"malformed answer"}));
    }
    (verdict, answer, attempt)
}

/// For Pi runs (which lack live RPC steer), drain any appended follow-up messages at each
/// turn boundary inside the same run and same forked session before accept/review/compression.
pub(crate) fn drain_pi_appends(
    meta: &Value,
    run: &Path,
    first: (String, String, i64),
    holder: Arc<AtomicI32>,
    grace: Arc<std::sync::Mutex<Option<f64>>>,
) -> (String, String, i64) {
    let (mut verdict, mut answer, mut attempts) = first;
    if crate::agy::is_agy(s(meta, "model"))
        || b(meta, "isReviewer")
        || b(meta, "isRework")
        || b(meta, "noAppend")
    {
        return (verdict, answer, attempts);
    }
    while verdict == "ok" && !lane::stopped() {
        let current_round = runs::max_round_result_num(run) + 1;
        match crate::pending_reply::take_or_close_in_run(run, current_round + 1) {
            Ok(crate::pending_reply::TakeInRun::Messages(batch)) => {
                if !answer.trim().is_empty() {
                    let formatted = format!("{}\n", answer.trim_end_matches('\n'));
                    let _ = write(
                        run.join(format!("round-{current_round}-result.md")),
                        &formatted,
                    );
                }
                let next_round = current_round + 1;
                let prompt_file = run.join(format!("append-round-{next_round}-prompt.md"));
                let merged_text = crate::pending_reply::format_merged_followup(&batch);
                let next = write(&prompt_file, format!("{merged_text}\n"))
                    .ok()
                    .and_then(|()| continuation_with_file(meta, run, &prompt_file));
                let Some(mut next_meta) = next else {
                    let _ = crate::pending_reply::revert_to_fallback(run, &batch);
                    break;
                };
                next_meta["noAppend"] = json!(true);
                next_meta["images"] = json!(crate::pending_reply::merged_images(&batch));
                let seqs: Vec<u64> = batch.iter().map(|it| it.seq).collect();
                log_event(
                    run,
                    json!({
                        "e": "append_delivered",
                        "round": next_round,
                        "seqs": seqs,
                        "count": batch.len(),
                        "mode": "in_run",
                    }),
                );
                crate::index::upsert_run(run);
                crate::board::refresh_for_run(run);
                let (v, a, att) =
                    attempts_raw(&next_meta, run, attempts + 1, holder.clone(), grace.clone());
                let resumed =
                    resume_transient(&next_meta, run, (v, a, att), holder.clone(), grace.clone());
                let (v, a, att) = resume_stalled(
                    &next_meta,
                    run,
                    (resumed.verdict, resumed.answer, resumed.attempts),
                    holder.clone(),
                    grace.clone(),
                );
                verdict = v;
                answer = a;
                attempts = att;
            }
            Ok(crate::pending_reply::TakeInRun::Closed) | Err(_) => {
                if current_round > 1 && !answer.trim().is_empty() {
                    let formatted = format!("{}\n", answer.trim_end_matches('\n'));
                    let _ = write(
                        run.join(format!("round-{current_round}-result.md")),
                        &formatted,
                    );
                }
                break;
            }
        }
    }
    (verdict, answer, attempts)
}

pub(crate) fn attempts_from(
    meta: &Value,
    run: &Path,
    first: i64,
    holder: Arc<AtomicI32>,
    grace: Arc<std::sync::Mutex<Option<f64>>>,
) -> (String, String, i64) {
    let (verdict, answer, attempt) = attempts_raw(meta, run, first, holder.clone(), grace.clone());
    let (verdict, mut answer, mut attempt) =
        drain_pi_appends(meta, run, (verdict, answer, attempt), holder.clone(), grace.clone());
    if verdict == "ok" {
        (answer, attempt) = compress_answer(meta, run, answer, attempt, holder, grace);
    }
    (verdict, answer, attempt)
}

fn compress_answer(
    meta: &Value,
    run: &Path,
    answer: String,
    attempt: i64,
    holder: Arc<AtomicI32>,
    grace: Arc<std::sync::Mutex<Option<f64>>>,
) -> (String, i64) {
    let Some(limit) = meta["maxAnswer"].as_u64() else {
        return (answer, attempt);
    };
    if answer.chars().count() as u64 <= limit.saturating_add(limit / 2)
        || run.join("compression.json").exists()
        || lane::stopped()
    {
        return (answer, attempt);
    }
    let original = run.join("result-original.md");
    let mut record = json!({"ok":false,"original":original,"maxAnswer":limit});
    let execute = || -> Res<(String, String)> {
        write(&original, &answer)?;
        let session = runs::events(run)
            .into_iter()
            .rev()
            .find(|e| s(e, "e") == "session" && !s(e, "id").is_empty())
            .ok_or("no saved session for answer compression")?;
        let mut continuation = meta.clone();
        continuation["fork"] = json!(agents::continuation_target(meta, s(&session, "id"))
            .ok_or("missing session file for answer compression")?);
        let prompt = run.join("compression-prompt.md");
        write(&prompt, format!("压缩到 {limit} 字以内，保留结论与证据。只答复文字，不执行命令或修改文件。 / Compress your previous answer to at most {limit} characters, preserving conclusions and evidence. Respond with text only.\n"))?;
        continuation["agentPromptFile"] = json!(prompt);
        continuation["noAppend"] = json!(true);
        log_event(run, json!({"e":"answer_compression","maxAnswer":limit}));
        agents::run_agent(&continuation, run, attempt + 1, holder, grace)
    };
    let mut used_attempt = attempt;
    let result = match execute() {
        Ok((verdict, compressed)) => {
            used_attempt += 1;
            // Same tolerance as the trigger: a shorter answer slightly over the limit beats the original.
            let length = compressed.chars().count() as u64;
            if verdict == "ok"
                && !compressed.trim().is_empty()
                && length <= limit.saturating_add(limit / 2)
                && length < answer.chars().count() as u64
            {
                record["ok"] = json!(true);
                Some(compressed)
            } else {
                record["error"] = json!(format!(
                    "compression returned {verdict}, {} characters",
                    compressed.chars().count()
                ));
                None
            }
        }
        Err(error) => {
            record["error"] = json!(error);
            None
        }
    };
    let _ = write_json(run.join("compression.json"), &record);
    (result.unwrap_or(answer), used_attempt)
}
pub(crate) struct PreAccept {
    pub state: String,
    pub sum: Value,
    pub rec: Recorded,
    pub changed: Vec<String>,
    pub can_accept: bool,
}

pub(crate) fn settle_pre_accept(
    meta: &mut Value,
    run: &Path,
    verdict: &str,
    setup_error: &Option<String>,
    holder: Arc<AtomicI32>,
    answer: &str,
) -> PreAccept {
    let mut state = if verdict == "ok" {
        "answered".to_string()
    } else {
        verdict.into()
    };
    let mut sum = json!({"state":state});
    if verdict == "stalled" {
        let reason = json(run.join("stall.json"));
        if reason.is_object() {
            sum["stall"] = reason;
        }
    }
    let initial = if setup_error.is_none() {
        changes::record(meta, run)
    } else {
        None
    };
    let inputs = strings(&meta["protectGenerated"]["inputs"]);
    let needs_generation = inputs.is_empty()
        || initial.as_ref().is_some_and(|rec| {
            rec.0
                .iter()
                .any(|c| worktree::matches_rule(s(c, "path"), &inputs))
        });
    let generated_checked = meta["protectGenerated"].is_object()
        && setup_error.is_none()
        && !lane::stopped()
        && needs_generation;
    let (generated_violations, generation_error) = if generated_checked {
        check_generated(meta, run, holder.clone())
    } else {
        (vec![], None)
    };
    let rec = if generated_checked {
        changes::record(meta, run)
    } else {
        initial
    };
    let changed = rec
        .as_ref()
        .map(|x| {
            x.0.iter()
                .map(|c| s(c, "path").to_string())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let question_kind = if verdict == "ok" {
        agents::classify_question(answer, changed.is_empty())
    } else {
        agents::QuestionKind::None
    };
    let question = question_kind == agents::QuestionKind::Blocking;
    if question {
        // A blocking question waits for the delegator; acceptance and escalation do not apply.
        sum["question"] = json!(true);
    } else if question_kind == agents::QuestionKind::TrailingNote {
        // Files changed without an opening stop-to-ask signal: run acceptance & review as usual,
        // and carry a factual note to the card.
        sum["answerHasQuestion"] = json!(true);
    }
    let source_changed = crate::source_watch::changed(meta);
    let attributed_source = if s(meta, "mode") == "write" || b(meta, "shell") {
        crate::source_watch::attributed(meta, run, &source_changed)
    } else {
        vec![]
    };
    let source_leaks = crate::source_watch::worktree_leaks(meta);
    let worktree_nm_links = crate::source_watch::worktree_source_node_modules_links(meta);
    let outside_write = !attributed_source.is_empty()
        || !source_leaks.is_empty()
        || !worktree_nm_links.is_empty();
    let protected = meta["protect"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>())
        .unwrap_or_default();
    let allowed = strings(&meta["allow"]);
    let generated_paths = meta["protectGenerated"]["paths"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect::<Vec<_>>();
    let protect_paths = if meta["worktree"].is_object() && s(meta, "mode") == "write" {
        worktree::pending_changed_paths(run, meta).unwrap_or_else(|| changed.clone())
    } else {
        changed.clone()
    };
    let mut violations = protect_paths
        .iter()
        .filter(|path| {
            if worktree::matches_rule(path, &allowed) { return false; }
            if generated_checked
                && generation_error.is_none()
                && worktree::matches_rule(path, &generated_paths)
            {
                return false;
            }
            protected.iter().any(|rule| {
                if rule.ends_with('/') {
                    path.starts_with(rule)
                } else {
                    path == rule
                }
            })
        })
        .cloned()
        .collect::<Vec<_>>();
    violations.extend(
        generated_violations
            .iter()
            .filter(|path| {
                !worktree::matches_rule(path, &allowed) && protected
                    .iter()
                    .any(|rule| worktree::matches_rule(path, &[rule.to_string()]))
            })
            .cloned(),
    );
    violations.sort();
    violations.dedup();
    if let Some((changes, totals)) = &rec {
        sum["changes"] = totals.clone();
        if let Some(pending) = worktree::pending_changes(run, meta) {
            sum["pendingChanges"] = pending;
        }
        if let Ok(Some(shape)) = changes::shape(meta, run, changes) {
            sum["shape"] = shape;
        }
    } else if !s(meta, "top").is_empty() && setup_error.is_none() {
        sum["warning"] = json!("could not snapshot the working tree; changes are unknown");
    }
    if s(meta, "mode") == "read-only" && !changed.is_empty() && verdict == "ok" {
        if meta["worktree"].is_object() {
            sum["readOnlyViolation"] = json!(changed);
            sum["warning"] = json!("the read-only run changed files in its own worktree; they stay there, never applied");
        } else {
            sum["workspaceChanged"] = json!(changed);
            sum["warning"] = json!("the working tree changed during this in-place read-only run; the changes may be the caller's own");
        }
    }
    if !violations.is_empty() {
        state = "rejected".into();
        sum["state"] = json!(state);
        sum["protectViolation"] = json!(violations);
        let reasons = meta["protectReasons"]
            .as_object()
            .map(|reasons| {
                reasons
                    .iter()
                    .filter(|(rule, _)| {
                        violations.iter().any(|path| {
                            path == *rule
                                || (rule.ends_with('/') && path.starts_with(rule.as_str()))
                        })
                    })
                    .map(|(path, reason)| (path.clone(), reason.clone()))
                    .collect::<serde_json::Map<String, Value>>()
            })
            .unwrap_or_default();
        if !reasons.is_empty() {
            sum["protectViolationReasons"] = json!(reasons);
        }
        sum["error"] = json!("protected paths were changed; review protectViolation and remove those changes before retrying");
        if !generated_violations.is_empty() {
            sum["error"] = json!("生成物被手改 / generated output was manually edited; it differs from generated.command output");
        }
    }
    if let Some(error) = &generation_error {
        state = "rejected".into();
        sum["state"] = json!(state);
        sum["error"] = json!(error);
    }
    let mut sync_markers_found = false;
    let sync = json(run.join("sync.json"));
    if b(&sync, "agent") {
        let top = Path::new(s(&meta["worktree"], "path"));
        let mut paths = changed.clone();
        paths.extend(strings(&sync["conflicts"]));
        paths.extend(changes::uncommitted(meta).unwrap_or_default());
        paths.sort();
        paths.dedup();
        let markers = paths
            .into_iter()
            .filter(|p| worktree::has_conflict_markers(&top.join(p)))
            .collect::<Vec<_>>();
        if !markers.is_empty() {
            sync_markers_found = true;
            state = "rejected".into();
            sum["state"] = json!(state);
            sum["syncConflictMarkers"] = json!(markers);
            sum["accept"] = json!({"ok":false,"error":"unresolved sync conflict markers"});
            sum["error"] = json!("resolve sync conflict markers before delivery");
        }
    }
    if !source_changed.is_empty() {
        sum["sourceWorkspaceChanges"] = json!(source_changed);
    }
    if outside_write {
        state = "rejected".into();
        sum["state"] = json!(state);
        let mut violation = if !source_leaks.is_empty() {
            source_leaks.clone()
        } else if !worktree_nm_links.is_empty() {
            worktree_nm_links.clone()
        } else {
            attributed_source.clone()
        };
        if !source_leaks.is_empty() && !attributed_source.is_empty() {
            violation.extend(attributed_source.iter().cloned());
            violation.sort();
            violation.dedup();
        }
        sum["sourceWriteViolation"] = json!(violation);
        if !source_leaks.is_empty() {
            sum["error"] = json!(format!(
                "source node_modules points into this worktree ({}); restore source dependencies before cleaning the worktree / 源仓库的 node_modules 指向了本工作树，清理工作树前请先恢复源仓库依赖",
                source_leaks.join(", ")
            ));
        } else if !worktree_nm_links.is_empty() {
            sum["error"] = json!(format!(
                "worktree node_modules symlinks into the source checkout ({}); package managers would follow it and overwrite the source checkout / 工作树的 node_modules 软链指向了源仓库，包管理器会顺着软链改写源仓库",
                worktree_nm_links.join(", ")
            ));
        }
        sum.as_object_mut().unwrap().remove("question");
    }
    if b(meta, "shell") && (!changed.is_empty() || outside_write) {
        state = "rejected".into();
        sum["state"] = json!(state);
        let mut paths = changed.clone();
        let mut src_hits = attributed_source.clone();
        src_hits.extend(source_leaks.iter().cloned());
        src_hits.extend(worktree_nm_links.iter().cloned());
        src_hits.sort();
        src_hits.dedup();
        paths.extend(src_hits.iter().map(|p| format!("source:{p}")));
        sum["readOnlyViolation"] = json!(paths);
        sum["error"] = json!("只读任务产生了写入 / read-only shell task wrote files");
        sum.as_object_mut().unwrap().remove("question");
    }
    let can_accept = violations.is_empty()
        && !outside_write
        && generation_error.is_none()
        && !sync_markers_found
        && verdict == "ok"
        && !question
        && !lane::stopped();
    PreAccept {
        state,
        sum,
        rec,
        changed,
        can_accept,
    }
}

pub(crate) fn finalize_post_accept(meta: &Value, run: &Path, state: &mut String, sum: &mut Value) {
    // Acceptance commands may edit files too: inspect the actual delivered tree.
    if let Ok(paths) = changes::uncommitted(meta) {
        if !paths.is_empty() {
            sum["commitsDiffer"] = json!(paths);
        }
    }
    let post_leaks = crate::source_watch::worktree_leaks(meta);
    if !post_leaks.is_empty() {
        let source_changed = crate::source_watch::changed(meta);
        if !source_changed.is_empty() {
            sum["sourceWorkspaceChanges"] = json!(source_changed);
        }
        *state = "rejected".into();
        sum["state"] = json!(*state);
        sum["sourceWriteViolation"] = json!(post_leaks);
        sum["error"] = json!(format!(
            "source node_modules points into this worktree ({}); restore source dependencies before cleaning the worktree / 源仓库的 node_modules 指向了本工作树，清理工作树前请先恢复源仓库依赖",
            post_leaks.join(", ")
        ));
        sum.as_object_mut().unwrap().remove("question");
    }
    let sync = json(run.join("sync.json"));
    if b(&sync, "agent") && sum["syncConflictMarkers"].is_null() {
        let top = Path::new(s(&meta["worktree"], "path"));
        let mut paths = strings(&sync["conflicts"]);
        paths.extend(changes::uncommitted(meta).unwrap_or_default());
        paths.sort();
        paths.dedup();
        let markers = paths
            .into_iter()
            .filter(|p| worktree::has_conflict_markers(&top.join(p)))
            .collect::<Vec<_>>();
        if !markers.is_empty() {
            *state = "rejected".into();
            sum["state"] = json!(*state);
            sum["syncConflictMarkers"] = json!(markers);
            sum["accept"] = json!({"ok":false,"error":"unresolved sync conflict markers"});
            sum["error"] = json!("resolve sync conflict markers before delivery");
        }
    }
}
fn generated_manifest(
    top: &Path,
    rules: &[String],
) -> Res<std::collections::BTreeMap<String, String>> {
    fn visit(
        top: &Path,
        path: &Path,
        out: &mut std::collections::BTreeMap<String, String>,
    ) -> Res<()> {
        use std::os::unix::fs::PermissionsExt;
        let info = match fs::symlink_metadata(path) {
            Ok(info) => info,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.to_string()),
        };
        if info.is_dir() {
            for item in fs::read_dir(path).map_err(|e| e.to_string())? {
                visit(top, &item.map_err(|e| e.to_string())?.path(), out)?;
            }
        } else {
            let bytes = if info.file_type().is_symlink() {
                use std::os::unix::ffi::OsStrExt;
                fs::read_link(path)
                    .map_err(|e| e.to_string())?
                    .as_os_str()
                    .as_bytes()
                    .to_vec()
            } else if info.is_file() {
                fs::read(path).map_err(|e| e.to_string())?
            } else {
                return Err(format!("unsupported generated file: {}", path.display()));
            };
            let digest = sha1_smol::Sha1::from(&bytes).digest();
            out.insert(
                path.strip_prefix(top)
                    .map_err(|e| e.to_string())?
                    .to_string_lossy()
                    .into(),
                format!(
                    "{}:{}:{digest}",
                    info.file_type().is_symlink(),
                    info.permissions().mode()
                ),
            );
        }
        Ok(())
    }
    let mut out = std::collections::BTreeMap::new();
    for rule in rules {
        visit(top, &top.join(rule.trim_end_matches('/')), &mut out)?;
    }
    Ok(out)
}
fn check_generated(
    meta: &Value,
    run: &Path,
    holder: Arc<AtomicI32>,
) -> (Vec<String>, Option<String>) {
    let spec = &meta["protectGenerated"];
    if !spec.is_object() || s(meta, "mode") != "write" {
        return (vec![], None);
    }
    let result = (|| -> Res<Vec<String>> {
        let top = Path::new(s(meta, "top"));
        let rules = spec["paths"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect::<Vec<_>>();
        let _slot = lane::acquire_shell_for_commands(
            "check protected generation",
            &[s(spec, "command")],
            None,
            Some(run),
            |ahead, _| {
                log_event(run, json!({"e":"queue","ahead":ahead}));
            },
        )?;
        if lane::stopped() {
            return Err("stopped before generation check".into());
        }
        let before = generated_manifest(top, &rules)?;
        let mut log = File::create(run.join("protect-generate.log")).map_err(|e| e.to_string())?;
        let (code, _) = run_shell(
            (s(spec, "command"), "generate"),
            top,
            run,
            &meta["env"],
            crate::worktree::generate_timeout_seconds()?,
            &mut log,
            Some(&holder),
        )?;
        if code != 0 {
            return Err(format!(
                "generated.command failed (exit {code}); see protect-generate.log"
            ));
        }
        let after = generated_manifest(top, &rules)?;
        Ok(before
            .keys()
            .chain(after.keys())
            .filter(|path| before.get(*path) != after.get(*path))
            .cloned()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect())
    })();
    match result {
        Ok(paths) => (paths, None),
        Err(error) => (vec![], Some(error)),
    }
}
/// The model a run asked Pi for; "default" when it left the choice to Pi.
fn model_label(meta: &Value) -> String {
    Some(s(meta, "model"))
        .filter(|m| !m.is_empty())
        .unwrap_or("default")
        .to_string()
}

/// An attempt on the session this run already has: Pi copies the saved session with `--fork`, so
/// the colleague keeps what it read and changed and only has to carry on. `None` when the attempt
/// saved no session (the agent failed before writing one) — there is nothing to continue.
fn continuation(meta: &Value, run: &Path) -> Option<Value> {
    continuation_with(meta, run, transient::PROMPT)
}

pub(crate) fn continuation_with_file(meta: &Value, run: &Path, prompt_file: &Path) -> Option<Value> {
    let id = runs::events(run)
        .into_iter()
        .rev()
        .find(|event| s(event, "e") == "session" && !s(event, "id").is_empty())
        .map(|event| s(&event, "id").to_string())?;
    let session = agents::continuation_target(meta, &id)?;
    let mut next = meta.clone();
    next["fork"] = json!(session);
    next["agentPromptFile"] = json!(prompt_file);
    // The images went out with the first message and stay in the session; attaching them to a
    // continuation would send them a second time for no reason.
    next["images"] = json!([]);
    // Same-session continuations (e.g. reviewer format-retry after a fallback model start)
    // must keep the slot pinned by the first attempt rather than re-running as a fresh session.
    if let Some(obj) = next.as_object_mut() {
        obj.remove("freshAgySession");
        obj.remove("preferredAgyAccount");
        obj.remove("stickyModelMissing");
        obj.remove("isAgy404Retry");
    }
    Some(next)
}

fn continuation_with(meta: &Value, run: &Path, message: &str) -> Option<Value> {
    let prompt = run.join("resume-prompt.md");
    write(&prompt, format!("{message}\n")).ok()?;
    continuation_with_file(meta, run, &prompt)
}

/// A command that hangs (a test waiting forever, a server that never exits) is killed at the
/// command stall limit. Killing the whole colleague then left no answer at all; instead the same
/// session gets one more turn that names the command, so the colleague can find what hung.
pub(crate) fn resume_stalled(
    meta: &Value,
    run: &Path,
    first: (String, String, i64),
    holder: Arc<AtomicI32>,
    grace: Arc<Mutex<Option<f64>>>,
) -> (String, String, i64) {
    let (verdict, answer, attempts) = first;
    let reason = json(run.join("stall.json"));
    if verdict != "stalled" || s(&reason, "kind") != "command" || lane::stopped() {
        return (verdict, answer, attempts);
    }
    let minutes = (n(&reason, "seconds") + 30) / 60;
    let message = format!(
        "Delegate stopped your command after {minutes} minutes without it finishing: `{}`. \
         Do not rerun it as is. Find what hung — run the narrower parts on their own, with a \
         timeout and per-test output — fix it if your change caused it, otherwise name it in \
         your answer, then finish the task.",
        s(&reason, "cmd")
    );
    let Some(next) = continuation_with(meta, run, &message) else {
        return (verdict, answer, attempts);
    };
    log_event(
        run,
        json!({"e":"resume","n":1,"error":"command stalled","detail":format!("命令停滞，续做一次：{}", s(&reason, "cmd"))}),
    );
    let attempts = attempts + 1;
    match agents::run_agent(&next, run, attempts, holder, grace) {
        Ok((outcome, text)) => (outcome, text, attempts),
        Err(failure) => {
            let _ = append(
                run.join("stderr.log"),
                &format!("supervisor error: {failure}\n"),
            );
            (verdict, answer, attempts)
        }
    }
}

/// Outcome of checking and (at most once) recovering from a Gemini/agy content-policy refusal
/// at the final conclusion step.
pub(crate) struct PolicyRecovery {
    pub(crate) verdict: String,
    pub(crate) answer: String,
    pub(crate) attempts: i64,
    pub(crate) refused: bool,
    pub(crate) rewrite_attempted: bool,
}

fn attempt_has_policy_refusal(run: &Path, attempt: i64) -> bool {
    let evs = runs::events(run);
    let mut saw_attempt = false;
    let mut matched = false;
    for ev in &evs {
        if ev.get("attempt").and_then(Value::as_i64) == Some(attempt) {
            saw_attempt = true;
            if s(ev, "e") == "turn_error"
                && crate::agy::is_policy_refusal_error(s(ev, "detail"))
            {
                matched = true;
            }
        }
    }
    if saw_attempt {
        return matched;
    }
    evs.iter()
        .rev()
        .find(|ev| s(ev, "e") == "turn_error")
        .is_some_and(|ev| crate::agy::is_policy_refusal_error(s(ev, "detail")))
}

/// If the final conclusion was blocked by Gemini/agy content-policy filtering, append ONE short
/// rewrite prompt at the tail of the SAME session (preserving prefix cache & model binding).
/// Never loops: a second failure marks `refused = true` so callers write a readable fallback and
/// flag status as 「结论被模型服务拒绝」 instead of treating it as a normal conclusion.
pub(crate) fn recover_policy_refusal(
    meta: &Value,
    run: &Path,
    first: (String, String, i64),
    holder: Arc<AtomicI32>,
    grace: Arc<Mutex<Option<f64>>>,
) -> PolicyRecovery {
    let (verdict, answer, attempts) = first;
    if lane::stopped() {
        return PolicyRecovery {
            verdict,
            answer,
            attempts,
            refused: false,
            rewrite_attempted: false,
        };
    }
    let answer_refused = verdict == "ok" && crate::agy::is_policy_refusal(&answer);
    let turn_err_refused = verdict == "failed"
        && answer.trim().is_empty()
        && attempt_has_policy_refusal(run, attempts);
    if !answer_refused && !turn_err_refused {
        return PolicyRecovery {
            verdict,
            answer,
            attempts,
            refused: false,
            rewrite_attempted: false,
        };
    }
    let prompt_file = run.join("policy-rewrite-prompt.md");
    let next = write(&prompt_file, format!("{}\n", crate::agy::POLICY_REWRITE_PROMPT))
        .ok()
        .and_then(|()| continuation_with_file(meta, run, &prompt_file))
        .map(|mut m| {
            m["noAppend"] = json!(true);
            m
        });
    let Some(next) = next else {
        log_event(
            run,
            json!({"e":"policy_rewrite_skipped","reason":"no saved session to continue"}),
        );
        return PolicyRecovery {
            verdict: if answer_refused { "ok".into() } else { verdict },
            answer: String::new(),
            attempts,
            refused: true,
            rewrite_attempted: false,
        };
    };
    log_event(
        run,
        json!({"e":"policy_rewrite","n":1,"detail":"最终结论被模型服务策略拦截，同会话尾部重写 1 次"}),
    );
    let next_attempt = attempts + 1;
    match agents::run_agent(&next, run, next_attempt, holder, grace) {
        Ok((rv, rtext))
            if rv == "ok"
                && !rtext.trim().is_empty()
                && !crate::agy::is_policy_refusal(&rtext) =>
        {
            log_event(
                run,
                json!({"e":"policy_rewrite_ok","attempt":next_attempt}),
            );
            PolicyRecovery {
                verdict: rv,
                answer: rtext,
                attempts: next_attempt,
                refused: false,
                rewrite_attempted: true,
            }
        }
        Ok((rv, _)) => {
            log_event(
                run,
                json!({"e":"policy_rewrite_failed","attempt":next_attempt,"verdict":rv}),
            );
            PolicyRecovery {
                verdict: if answer_refused { "ok".into() } else { verdict },
                answer: String::new(),
                attempts: next_attempt,
                refused: true,
                rewrite_attempted: true,
            }
        }
        Err(failure) => {
            let _ = append(
                run.join("stderr.log"),
                &format!("supervisor error: {failure}\n"),
            );
            log_event(
                run,
                json!({"e":"policy_rewrite_failed","attempt":next_attempt,"error":clip(&failure,200)}),
            );
            PolicyRecovery {
                verdict: if answer_refused { "ok".into() } else { verdict },
                answer: String::new(),
                attempts: next_attempt,
                refused: true,
                rewrite_attempted: true,
            }
        }
    }
}

fn format_policy_refused_result(
    run: &Path,
    meta: &Value,
    files: &[String],
    rewrite_attempted: bool,
) -> String {
    let run_id = crate::events::run_id_for(run, meta);
    let review_path = run.join("review.md");
    let mut lines = vec![if rewrite_attempted {
        "结论被模型服务拒绝（已在原会话尾部重写 1 次仍被内容策略拦截）；工作区改动已保留，不当作正常结论。".to_string()
    } else {
        "结论被模型服务拒绝（被内容策略拦截且无可用会话续写）；工作区改动已保留，不当作正常结论。".to_string()
    }];
    if review_path.is_file() {
        lines.push(format!("- 审查报告：{}", review_path.display()));
    } else {
        lines.push("- 审查报告：无（未生成 review.md）".to_string());
    }
    if files.is_empty() {
        lines.push(format!("- 改动文件清单：无改动（或查 `delegate files {run_id}`）"));
    } else {
        let preview = if files.len() <= 10 {
            files.join(", ")
        } else {
            format!("{} 等 {} 个文件", files[..10].join(", "), files.len())
        };
        lines.push(format!(
            "- 改动文件清单：`delegate files {run_id}`（{} 个：{preview}）",
            files.len()
        ));
    }
    format!("{}\n", lines.join("\n"))
}

/// What a run did after waiting out an upstream outage.
pub(crate) struct Resumed {
    pub(crate) verdict: String,
    pub(crate) answer: String,
    pub(crate) attempts: i64,
    pub(crate) resumes: i64,
    pub(crate) error: String,
    pub(crate) auth_failed: bool,
}

/// A provider outage is not the task failing: wait for it to pass, check through Pi that the
/// model answers again, then let the same session carry on in this run — same model, same
/// worktree, changes kept. Only when the tries run out does the run fail (and escalate) as before.
///
/// For `agy` OAuth2 401 (`Kind::AuthRefresh`), wait once and re-probe once so `agy` can refresh
/// its access token; if the re-probe or resumed attempt still fails, judge permanent failure.
pub(crate) fn resume_transient(
    meta: &Value,
    run: &Path,
    first: (String, String, i64),
    holder: Arc<AtomicI32>,
    grace: Arc<Mutex<Option<f64>>>,
) -> Resumed {
    let (mut verdict, mut answer, mut attempts) = first;
    let waits = transient::waits();
    let is_agy =
        crate::agy::is_agy(s(meta, "model")) || s(meta, "agent") == crate::agy::BIN;
    let (mut tried, mut resumes, mut error) = (0usize, 0i64, String::new());
    let mut auth_probed = false;
    let mut auth_failed = false;
    while verdict == "failed" && !lane::stopped() {
        let Some((found_kind, found)) = transient::ended_by_kind(run, attempts) else {
            break;
        };
        if found_kind == transient::Kind::AuthRefresh {
            if !is_agy {
                break;
            }
            if auth_probed || waits.is_empty() {
                auth_failed = true;
                error.clear();
                break;
            }
            auth_probed = true;
            let wait = waits[tried.min(waits.len() - 1)];
            tried += 1;
            let waiting = format!(
                "agy 401 鉴权过期，等待 {}s 后重探刷新令牌（仅 1 次）",
                (wait * 10.0).round() / 10.0
            );
            log_event(
                run,
                json!({"e":"resume","n":tried,"waitSeconds":wait,"kind":"auth_refresh","error":found,"detail":waiting}),
            );
            if !transient::wait(wait) {
                break;
            }
            let bin = Some(s(meta, "agentBin"))
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
                .or_else(|| agents::agent_bin(crate::agy::colleague(s(meta, "model"))));
            let pinned_acct = {
                let disk = json(run.join("meta.json"));
                let d = s(&disk, "agyAccount");
                if !d.is_empty() {
                    Some(d.to_string())
                } else {
                    let m = s(meta, "agyAccount");
                    (!m.is_empty()).then(|| m.to_string())
                }
            };
            let down = match bin {
                Some(bin) => probe::recovered_for_account(
                    &bin,
                    s(meta, "model"),
                    &meta["env"],
                    &meta["agy"],
                    transient::probe_timeout(),
                    pinned_acct.as_deref(),
                ),
                None => Err("missing required tools: agy".to_string()),
            };
            if let Err(down) = down {
                log_event(
                    run,
                    json!({"e":"resume_skipped","n":tried,"kind":"auth_refresh","error":down}),
                );
                if let Some(ref acct) = pinned_acct {
                    let _ = crate::agy_accounts::mark_slot_auth_failed(acct, epoch() as i64, &down);
                }
                auth_failed = true;
                error.clear();
                break;
            }
            let next = match continuation(meta, run) {
                Some(next) => next,
                None if attempts == 1 => meta.clone(),
                None => {
                    log_event(
                        run,
                        json!({"e":"resume_skipped","n":tried,"kind":"auth_refresh","error":"no saved session to continue"}),
                    );
                    auth_failed = true;
                    error.clear();
                    break;
                }
            };
            resumes += 1;
            attempts += 1;
            match agents::run_agent(&next, run, attempts, holder.clone(), grace.clone()) {
                Ok((outcome, text)) => {
                    verdict = outcome;
                    answer = text;
                }
                Err(failure) => {
                    error = failure.clone();
                    let _ = append(
                        run.join("stderr.log"),
                        &format!("supervisor error: {failure}\n"),
                    );
                    auth_failed = true;
                    break;
                }
            }
            continue;
        }
        if tried >= waits.len() {
            break;
        }
        error = found;
        let wait = waits[tried];
        tried += 1;
        let waiting = format!(
            "上游中断，第 {tried} 次续做，等待 {}s",
            (wait * 10.0).round() / 10.0
        );
        log_event(
            run,
            json!({"e":"resume","n":tried,"waitSeconds":wait,"error":error,"detail":waiting}),
        );
        if !transient::wait(wait) {
            break;
        }
        // Ask the same executable the attempt ran on: Pi and rpi keep different sessions.
        let bin = Some(s(meta, "agentBin"))
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .or_else(|| agents::agent_bin(crate::agy::colleague(s(meta, "model"))));
        let down = match bin {
            Some(bin) => probe::recovered(
                &bin,
                s(meta, "model"),
                &meta["env"],
                &meta["agy"],
                transient::probe_timeout(),
            ),
            None => Err("missing required tools: pi".to_string()),
        };
        if let Err(down) = down {
            // Still down: sending the task would fail again, so spend no attempt on it.
            log_event(run, json!({"e":"resume_skipped","n":tried,"error":down}));
            continue;
        }
        let next = match continuation(meta, run) {
            Some(next) => next,
            None if attempts == 1 => meta.clone(),
            None => {
                log_event(
                    run,
                    json!({"e":"resume_skipped","n":tried,"error":"no saved session to continue"}),
                );
                break;
            }
        };
        resumes += 1;
        attempts += 1;
        match agents::run_agent(&next, run, attempts, holder.clone(), grace.clone()) {
            Ok((outcome, text)) => {
                verdict = outcome;
                answer = text;
            }
            Err(failure) => {
                error = failure.clone();
                let _ = append(
                    run.join("stderr.log"),
                    &format!("supervisor error: {failure}\n"),
                );
                break;
            }
        }
    }
    if lane::stopped() {
        verdict = "stopped".into();
    }
    if auth_failed && is_agy {
        let disk = json(run.join("meta.json"));
        let acct = {
            let d = s(&disk, "agyAccount");
            if !d.is_empty() { d } else { s(meta, "agyAccount") }
        };
        if !acct.is_empty() {
            let _ = crate::agy_accounts::mark_slot_auth_failed(acct, epoch() as i64, "agy 401 auth failed");
        }
    }
    Resumed {
        verdict,
        answer,
        attempts,
        resumes,
        error,
        auth_failed,
    }
}
fn escalate(
    meta: &mut Value,
    run: &Path,
    state: &str,
    recorded: bool,
    changed: &[String],
    protected: bool,
) -> Res<bool> {
    if runs::agent_pinned(meta)
        || protected
        || !["malformed", "failed", "timeout", "rejected"].contains(&state)
    {
        return Ok(false);
    }
    if !changed.is_empty() || (s(meta, "mode") != "read-only" && !recorded) {
        return Ok(false);
    }
    let candidates = meta["tierCandidates"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let Some(next) = crate::models::next_candidate(
        s(meta, "model"),
        &candidates,
        meta["tierCandidateIndex"].as_u64().unwrap_or(0) as usize,
    ) else {
        return Ok(false);
    };
    if meta["images"].as_array().is_some_and(|a| !a.is_empty()) {
        let listed = agents::pi_models();
        crate::models::guard_images(s(&next, "model"), &listed)?;
    }
    meta["escalatedFrom"] = json!(model_label(meta));
    meta["model"] = next["model"].clone();
    meta["modelName"] = next["name"].clone();
    meta["tierCandidateIndex"] = next["index"].clone();
    meta["thinking"] = next["thinking"].clone();
    meta["fork"] = Value::Null;
    meta["freshAgySession"] = json!(true);
    // The next model may run on the other colleague (Pi or agy); a fresh session there.
    let colleague = crate::agy::colleague(s(meta, "model"));
    if s(meta, "agent") != colleague {
        let (bin, version) = agents::agent_identity(colleague)?;
        meta["agent"] = json!(colleague);
        meta["agentBin"] = json!(bin);
        meta["agentVersion"] = json!(version);
    }
    sync_agy_account_fields(run, meta);
    if let Some(obj) = meta.as_object_mut() {
        obj.remove("agyAccount");
        obj.remove("agyAccountSwitch");
    }
    write_meta_preserving_caller(run, meta)?;
    Ok(true)
}

fn collect_modified_files_index(workdir: &Path) -> Vec<String> {
    let Ok(out) = git(workdir, &["status", "--porcelain"]) else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&out);
    let mut files: Vec<String> = text
        .lines()
        .filter_map(|line| {
            if line.len() < 4 {
                return None;
            }
            let path = line[3..].trim();
            if path.is_empty() {
                None
            } else {
                Some(path.to_string())
            }
        })
        .collect();
    files.sort();
    files.dedup();
    files
}

/// Build an index-style handoff prompt when a writer exhausts its `agy` account mid-run.
/// Includes:
/// 1. Original `prompt.md`
/// 2. Already-consumed `in_run` follow-up messages from `appends.json`
/// 3. Current rework round's `verdict_file` (when in a rework round)
/// 4. Index of modified files in `workdir` (instructing the new session to run `git status` / `git diff`
///    and continue without inlining a huge diff).
pub(crate) fn build_writer_handoff_prompt(
    run: &Path,
    workdir: &Path,
    verdict_file: Option<&Path>,
) -> String {
    let mut sections: Vec<String> = Vec::new();
    sections.push(
        "上一会话在执行中途遇到账号额度耗尽，已自动切换账号开启新会话接力。\n\
         当前工作目录与所有已有文件改动均保留在磁盘上。\n\
         请先执行 `git status` 和 `git diff` 核对已有改动，在此基础上继续完成任务，不要推翻已完成的正确改动。"
            .to_string(),
    );

    let orig_prompt = read(run.join("prompt.md"));
    if !orig_prompt.trim().is_empty() {
        sections.push(format!("## 原始任务说明\n\n{}", orig_prompt.trim()));
    }

    let delivered = crate::pending_reply::delivered_in_run_items(run);
    if !delivered.is_empty() {
        let mut lines = Vec::new();
        for item in &delivered {
            lines.push(format!(
                "### 追加 #{}（{}）\n\n{}",
                item.seq,
                item.queued_at,
                item.message.trim()
            ));
        }
        if let Some(note) = crate::pending_reply::merge_git_ignored_notes(&delivered) {
            lines.push(note);
        }
        sections.push(format!(
            "## 运行期间已消费的追加指令（必须一并落实）\n\n{}",
            lines.join("\n\n")
        ));
    }

    if let Some(vf) = verdict_file {
        let verdict_text = read(vf);
        if !verdict_text.trim().is_empty() {
            sections.push(format!(
                "## 本轮返工审查意见（原文：{}）\n\n{}",
                vf.display(),
                verdict_text.trim()
            ));
        }
    }

    let modified = collect_modified_files_index(workdir);
    if modified.is_empty() {
        sections.push(
            "## 当前工作区已改动文件索引\n\n（当前无未提交改动，请先运行 `git status` / `git log -n 3` 确认状态后继续）"
                .to_string(),
        );
    } else {
        let max_show = 40usize;
        let mut list: Vec<String> = modified
            .iter()
            .take(max_show)
            .map(|p| format!("- `{p}`"))
            .collect();
        if modified.len() > max_show {
            list.push(format!("- … 等共 {} 个文件", modified.len()));
        }
        sections.push(format!(
            "## 当前工作区已改动文件索引（共 {} 个，请先执行 `git status` / `git diff` 查看后再续做）\n\n{}",
            modified.len(),
            list.join("\n")
        ));
    }

    let max_round = runs::max_round_result_num(run);
    if max_round > 0 {
        let mut refs = Vec::new();
        for r in 1..=max_round {
            let p = run.join(format!("round-{r}-result.md"));
            if p.is_file() {
                refs.push(format!("- `{}`", p.display()));
            }
        }
        if !refs.is_empty() {
            sections.push(format!(
                "## 先前轮次答复原文索引（按需查看）\n\n{}",
                refs.join("\n")
            ));
        }
    }

    format!("{}\n", sections.join("\n\n"))
}

/// Handle mid-run `agy` quota exhaustion inside the same supervisor process (at most once per run):
/// - Writer (`mode == "write"`): opens a fresh session on another healthy slot with an index-style
///   handoff prompt (`prompt.md` + delivered `appends.json` + rework `verdict_file` + modified files index).
/// - Read-only run (`mode == "read-only"`): reruns the original `prompt.md` once on another slot.
/// - Reviewers NEVER use this helper (handled by full-template retry in `review.rs`).
pub(crate) fn try_agy_exhaustion_handoff(
    meta: &mut Value,
    run: &Path,
    first: (String, String, i64),
    verdict_file: Option<&Path>,
    holder: Arc<AtomicI32>,
    grace: Arc<Mutex<Option<f64>>>,
) -> (String, String, i64) {
    let (verdict, answer, attempts) = first;
    if verdict != "failed" || lane::stopped() {
        return (verdict, answer, attempts);
    }
    let model = s(meta, "model").to_string();
    let is_agy = crate::agy::is_agy(&model) || s(meta, "agent") == crate::agy::BIN;
    if !is_agy || b(meta, "isReviewer") || b(meta, "isExtraReviewer") {
        return (verdict, answer, attempts);
    }
    sync_agy_account_fields(run, meta);
    if meta["agyHandoff"].is_object() {
        return (verdict, answer, attempts);
    }
    if !crate::agy_accounts::is_auto_mode_enabled() {
        return (verdict, answer, attempts);
    }
    let Some(err_detail) = crate::agy_accounts::attempt_quota_exhausted_error(run, attempts) else {
        return (verdict, answer, attempts);
    };
    let from_acct = s(meta, "agyAccount").to_string();
    if from_acct.is_empty() {
        return (verdict, answer, attempts);
    }
    let now_ep = epoch() as i64;
    let _ = crate::agy_accounts::mark_slot_quota_exhausted_passive(&from_acct, &model, now_ep);

    let thinking = s(meta, "thinking").to_string();
    let Some(to_acct) = crate::agy_accounts::select_handoff_target(
        &from_acct,
        &model,
        &thinking,
        Some(run),
        false,
    ) else {
        return (verdict, answer, attempts);
    };

    if let Some(pool) = crate::agy_accounts::classify_model_pool(&model) {
        let _ = crate::agy_accounts::set_pool_current_in(&state_dir(), pool, &to_acct);
    }

    let mode = s(meta, "mode").to_string();
    let is_write = mode == "write";
    let prompt_file = if is_write {
        let p = run.join("handoff-prompt.md");
        let body = build_writer_handoff_prompt(run, Path::new(s(meta, "workdir")), verdict_file);
        if write(&p, body).is_err() {
            return (verdict, answer, attempts);
        }
        p
    } else {
        run.join("prompt.md")
    };

    let reason = if is_write {
        "运行中额度耗尽，新会话接力".to_string()
    } else {
        "运行中额度耗尽，换号重跑".to_string()
    };
    let at = iso();
    let pool_key = crate::agy_accounts::classify_model_pool(&model).map(|p| p.key().to_string());
    let handoff_record = json!({
        "from": from_acct,
        "to": to_acct,
        "role": "author",
        "mode": mode,
        "reason": reason,
        "error": clip(&err_detail, 200),
        "at": at,
    });
    let mut sw_record = json!({
        "kind": "handoff",
        "from": from_acct,
        "to": to_acct,
        "reason": reason,
        "at": at,
    });
    if let Some(ref pk) = pool_key {
        sw_record["pool"] = json!(pk);
    }

    meta["agyHandoff"] = handoff_record.clone();
    meta["agyAccountSwitch"] = sw_record.clone();
    let mut disk = json(run.join("meta.json"));
    if disk.is_object() {
        disk["agyHandoff"] = handoff_record;
        disk["agyAccountSwitch"] = sw_record;
        let _ = write_json(run.join("meta.json"), &disk);
    }

    let run_id = crate::events::run_id_for(run, meta);
    let repo = crate::events::repo_for_meta(meta);
    let mut ev_payload = json!({
        "role": "author",
        "mode": mode,
        "from": from_acct,
        "to": to_acct,
        "model": model,
        "reason": reason,
    });
    if let Some(ref pk) = pool_key {
        ev_payload["pool"] = json!(pk);
    }
    let mut run_ev = ev_payload.clone();
    run_ev["e"] = json!("agy_account_handoff");
    run_ev["run"] = json!(&run_id);
    log_event(run, run_ev);
    crate::events::emit(&run_id, &repo, "agy_account_handoff", ev_payload);

    let mut next_meta = meta.clone();
    next_meta["fork"] = Value::Null;
    next_meta["agentPromptFile"] = json!(prompt_file);
    next_meta["freshAgySession"] = json!(true);
    next_meta["preferredAgyAccount"] = json!(&to_acct);
    next_meta["isAgyHandoff"] = json!(true);
    if let Some(obj) = next_meta.as_object_mut() {
        obj.remove("agyAccount");
    }

    let (v, a, att) = attempts_from(&next_meta, run, attempts + 1, holder.clone(), grace.clone());
    sync_agy_account_fields(run, meta);
    let resumed = resume_transient(&next_meta, run, (v, a, att), holder.clone(), grace.clone());
    let (v, a, att) = resume_stalled(
        &next_meta,
        run,
        (resumed.verdict, resumed.answer, resumed.attempts),
        holder,
        grace,
    );
    sync_agy_account_fields(run, meta);
    (v, a, att)
}

/// Build the fresh-reply prompt used when a sticky `agy` continuation fails at startup because
/// the original account's catalog does not include the selected model.
fn build_model_missing_fresh_prompt(run: &Path, meta: &Value) -> String {
    let reply_body = read(run.join("prompt.md"));
    let reply_trimmed = reply_body.trim();
    let ancestors = crate::runs::chain_ancestors_to_run(run);
    if ancestors.len() >= 2 {
        let parent = &ancestors[ancestors.len() - 2];
        let parent_meta = json(parent.join("meta.json"));
        let composed = crate::launch::compose_fresh_reply_prompt(parent, &parent_meta, reply_trimmed);
        return format!("{composed}\n");
    }
    let parent_id = s(meta, "parent");
    if !parent_id.is_empty() {
        if let Some(base) = run.parent() {
            let parent = base.join(parent_id);
            if parent.join("meta.json").is_file() {
                let parent_meta = json(parent.join("meta.json"));
                let composed =
                    crate::launch::compose_fresh_reply_prompt(&parent, &parent_meta, reply_trimmed);
                return format!("{composed}\n");
            }
        }
    }
    if reply_trimmed.is_empty() {
        String::new()
    } else {
        format!(
            "（这是同一任务的新会话：worktree 里保留着前几轮的改动，先看清现状再接着做。）\n\n{reply_trimmed}\n"
        )
    }
}

/// Handle startup-time `agy` unrecognized-model failure on a sticky `reply` continuation
/// (at most once per run):
/// - Triggers ONLY when `verdict == "failed"`, the attempt was a sticky `agy` continuation
///   (`fork` + `agyAccount` non-empty), not a reviewer, not already retried (`agyModelFallback`),
///   and `attempt_unrecognized_model_error` matches the strict unrecognized-model message.
/// - Records the discovered model catalog in `agy-quota.json` so subsequent replies switch
///   pre-launch without wasting a startup attempt.
/// - Switches to the current selected account (`use <id>` or `auto`), keeping the same worktree
///   and opening a fresh session with the fresh-reply prompt.
pub(crate) fn try_agy_model_missing_fresh_retry(
    meta: &mut Value,
    run: &Path,
    first: (String, String, i64),
    holder: Arc<AtomicI32>,
    grace: Arc<Mutex<Option<f64>>>,
) -> (String, String, i64) {
    let (verdict, answer, attempts) = first;
    if verdict != "failed" || lane::stopped() {
        return (verdict, answer, attempts);
    }
    let model = s(meta, "model").to_string();
    let is_agy = crate::agy::is_agy(&model) || s(meta, "agent") == crate::agy::BIN;
    if !is_agy || b(meta, "isReviewer") || b(meta, "isExtraReviewer") {
        return (verdict, answer, attempts);
    }
    sync_agy_account_fields(run, meta);
    if meta["agyModelFallback"].is_object() {
        return (verdict, answer, attempts);
    }
    let fork = s(meta, "fork").to_string();
    let from_acct = s(meta, "agyAccount").to_string();
    if from_acct.is_empty() {
        return (verdict, answer, attempts);
    }
    let Some(unrec) = crate::agy_accounts::attempt_unrecognized_model_error(run, attempts) else {
        return (verdict, answer, attempts);
    };
    let thinking = s(meta, "thinking").to_string();
    let eff_model = crate::agy_accounts::effective_agy_model_id(&model, &thinking);
    let _ = crate::agy_accounts::invalidate_and_refresh_slot_model_catalog(&from_acct, &eff_model);

    let Some(to_acct) = crate::agy_accounts::select_account_for_missing_model(
        &from_acct,
        &model,
        &thinking,
        Some(run),
    ) else {
        return (verdict, answer, attempts);
    };
    if to_acct == from_acct {
        return (verdict, answer, attempts);
    }

    let prompt_file = if !fork.is_empty() {
        let p = run.join("fresh-reply-prompt.md");
        let body = build_model_missing_fresh_prompt(run, meta);
        if write(&p, body).is_err() {
            return (verdict, answer, attempts);
        }
        Some(p)
    } else {
        None
    };

    let reason = if eff_model.is_empty() {
        format!("原账号 {from_acct} 不含所选模型，已换到 {to_acct} 开新会话")
    } else {
        format!("原账号 {from_acct} 不含 {eff_model}，已换到 {to_acct} 开新会话")
    };
    let at = iso();
    let pool_key = crate::agy_accounts::classify_model_pool(&model).map(|p| p.key().to_string());
    let fallback_record = json!({
        "from": from_acct,
        "to": to_acct,
        "model": eff_model,
        "reason": reason,
        "error": clip(&unrec.detail, 200),
        "at": at,
    });
    let mut sw_record = json!({
        "kind": "model_missing",
        "from": from_acct,
        "to": to_acct,
        "reason": reason,
        "at": at,
    });
    if !eff_model.is_empty() {
        sw_record["model"] = json!(&eff_model);
    }
    if let Some(ref pk) = pool_key {
        sw_record["pool"] = json!(pk);
    }

    meta["agyModelFallback"] = fallback_record.clone();
    meta["agyAccountSwitch"] = sw_record.clone();
    let mut disk = json(run.join("meta.json"));
    if disk.is_object() {
        disk["agyModelFallback"] = fallback_record.clone();
        disk["agyAccountSwitch"] = sw_record;
        let _ = write_json(run.join("meta.json"), &disk);
    }

    let run_id = crate::events::run_id_for(run, meta);
    let repo = crate::events::repo_for_meta(meta);
    let mut ev_payload = json!({
        "from": from_acct,
        "to": to_acct,
        "model": model,
        "effectiveModel": eff_model,
        "reason": reason,
    });
    if let Some(ref pk) = pool_key {
        ev_payload["pool"] = json!(pk);
    }
    let mut run_ev = ev_payload.clone();
    run_ev["e"] = json!("agy_account_model_fallback");
    run_ev["run"] = json!(&run_id);
    log_event(run, run_ev);
    crate::events::emit(&run_id, &repo, "agy_account_model_fallback", ev_payload);

    let mut next_meta = meta.clone();
    next_meta["fork"] = Value::Null;
    if let Some(ref pf) = prompt_file {
        next_meta["agentPromptFile"] = json!(pf);
    }
    next_meta["freshAgySession"] = json!(true);
    next_meta["preferredAgyAccount"] = json!(&to_acct);
    next_meta["agyModelFallback"] = fallback_record;
    if let Some(obj) = next_meta.as_object_mut() {
        obj.remove("agyAccount");
    }

    let stderr_offset = fs::metadata(run.join("stderr.log"))
        .map(|m| m.len())
        .unwrap_or(0);
    let (v, a, att) = attempts_from(&next_meta, run, attempts + 1, holder.clone(), grace.clone());
    sync_agy_account_fields(run, meta);
    if v == "failed"
        && crate::agy_accounts::attempt_unrecognized_model_error_since(run, att, stderr_offset)
            .is_some()
    {
        let _ =
            crate::agy_accounts::invalidate_and_refresh_slot_model_catalog(&to_acct, &eff_model);
        return (v, a, att);
    }
    let resumed = resume_transient(&next_meta, run, (v, a, att), holder.clone(), grace.clone());
    let (v, a, att) = resume_stalled(
        &next_meta,
        run,
        (resumed.verdict, resumed.answer, resumed.attempts),
        holder,
        grace,
    );
    sync_agy_account_fields(run, meta);
    (v, a, att)
}

/// Build the fresh-session prompt used when an `agy` attempt fails with an upstream
/// `NOT_FOUND (code 404)` server error: preserves the original task context first (including
/// parent brief for sticky continuations, delivered `in_run` appends, and any rework verdict),
/// and appends a concise continuation notice afterwards.
pub(crate) fn build_agy_404_retry_prompt(
    run: &Path,
    meta: &Value,
    verdict_file: Option<&Path>,
) -> String {
    let mut sections: Vec<String> = Vec::new();
    let base_context = if !s(meta, "fork").is_empty() {
        let composed = build_model_missing_fresh_prompt(run, meta);
        composed.trim().to_string()
    } else {
        read(run.join("prompt.md")).trim().to_string()
    };
    if !base_context.is_empty() {
        sections.push(base_context);
    }

    let delivered = crate::pending_reply::delivered_in_run_items(run);
    if !delivered.is_empty() {
        let mut lines = Vec::new();
        for item in &delivered {
            lines.push(format!(
                "### 追加 #{}（{}）\n\n{}",
                item.seq,
                item.queued_at,
                item.message.trim()
            ));
        }
        if let Some(note) = crate::pending_reply::merge_git_ignored_notes(&delivered) {
            lines.push(note);
        }
        sections.push(format!(
            "## 运行期间已消费的追加指令（必须一并落实）\n\n{}",
            lines.join("\n\n")
        ));
    }

    if let Some(vf) = verdict_file {
        let verdict_text = read(vf);
        if !verdict_text.trim().is_empty() {
            sections.push(format!(
                "## 本轮返工审查意见（原文：{}）\n\n{}",
                vf.display(),
                verdict_text.trim()
            ));
        }
    }

    let notice = if s(meta, "mode") == "read-only" {
        "---\n\n\
         【自动续跑提示】上一次因上游偶发 404（NOT_FOUND）中断，已原地开启新会话续接。\
         请继续完成上述只读任务并给出完整结论。"
    } else {
        "---\n\n\
         【自动续跑提示】上一次因上游偶发 404（NOT_FOUND）中断，已原地开启新会话续接（当前 worktree 已有未提交改动均保留）。\
         请先检查当前 worktree 的 `git status` / `git diff` 核对已有改动，在此基础上继续完成剩余工作与验收，不要推翻已完成的正确改动。"
    };
    sections.push(notice.to_string());

    format!("{}\n", sections.join("\n\n"))
}

/// Handle transient upstream `agy` server `NOT_FOUND (code 404)` entity-not-found errors
/// inside the same supervisor process (STRICTLY at most once per run lifecycle):
/// - Triggers ONLY when `verdict == "failed"`, `!lane::stopped()`, colleague is `agy`,
///   not a reviewer, not yet recovered (`!meta["agy404AutoRecovered"]`), and
///   `attempt_agy_404_error` strictly matches `NOT_FOUND (code 404)` / `AGY_ERROR` 404.
/// - Persists `agy404AutoRecovered: true` in `meta.json` BEFORE spawning the retry so a 2nd
///   404 (in the same round or a later rework round) fails immediately without looping.
/// - Opens a fresh `agy` session in the same worktree (keeping uncommitted changes and the
///   existing account-selection policy, without reusing the disappeared server session id).
pub(crate) fn try_agy_404_auto_retry(
    meta: &mut Value,
    run: &Path,
    first: (String, String, i64),
    verdict_file: Option<&Path>,
    holder: Arc<AtomicI32>,
    grace: Arc<Mutex<Option<f64>>>,
) -> (String, String, i64) {
    let (verdict, answer, attempts) = first;
    if verdict != "failed" || lane::stopped() {
        return (verdict, answer, attempts);
    }
    let model = s(meta, "model").to_string();
    let is_agy = crate::agy::is_agy(&model) || s(meta, "agent") == crate::agy::BIN;
    if !is_agy || b(meta, "isReviewer") || b(meta, "isExtraReviewer") {
        return (verdict, answer, attempts);
    }
    sync_agy_account_fields(run, meta);
    if b(meta, "agy404AutoRecovered") || meta["agy404AutoRecovery"].is_object() {
        return (verdict, answer, attempts);
    }
    let Some(err_detail) = crate::agy_accounts::attempt_agy_404_error(run, attempts) else {
        return (verdict, answer, attempts);
    };

    let prompt_file = run.join("agy-404-retry-prompt.md");
    let body = build_agy_404_retry_prompt(run, meta, verdict_file);
    if write(&prompt_file, body).is_err() {
        return (verdict, answer, attempts);
    }

    let mode = s(meta, "mode").to_string();
    let at = iso();
    let next_attempt = attempts + 1;
    let recovery_record = json!({
        "attempt": attempts,
        "nextAttempt": next_attempt,
        "model": model,
        "error": clip(&err_detail, 200),
        "at": at,
    });

    meta["agy404AutoRecovered"] = json!(true);
    meta["agy404AutoRecovery"] = recovery_record.clone();
    let mut disk = json(run.join("meta.json"));
    if disk.is_object() {
        disk["agy404AutoRecovered"] = json!(true);
        disk["agy404AutoRecovery"] = recovery_record.clone();
        let _ = write_json(run.join("meta.json"), &disk);
    }

    let run_id = crate::events::run_id_for(run, meta);
    let repo = crate::events::repo_for_meta(meta);
    let ev_payload = json!({
        "attempt": attempts,
        "nextAttempt": next_attempt,
        "model": model,
        "mode": mode,
        "error": clip(&err_detail, 200),
        "reason": "上游偶发 NOT_FOUND (404)，原地新会话自动续跑（限 1 次）",
    });
    let mut run_ev = ev_payload.clone();
    run_ev["e"] = json!("agy_404_auto_retry");
    run_ev["run"] = json!(&run_id);
    log_event(run, run_ev);
    crate::events::emit(&run_id, &repo, "agy_404_auto_retry", ev_payload);

    let mut next_meta = meta.clone();
    next_meta["fork"] = Value::Null;
    next_meta["agentPromptFile"] = json!(prompt_file);
    next_meta["freshAgySession"] = json!(true);
    next_meta["isAgy404Retry"] = json!(true);
    if verdict_file.is_some() {
        next_meta["isRework"] = json!(true);
    }
    if let Some(obj) = next_meta.as_object_mut() {
        obj.remove("agyAccount");
        obj.remove("preferredAgyAccount");
    }

    let (v, a, att) = attempts_from(&next_meta, run, next_attempt, holder.clone(), grace.clone());
    sync_agy_account_fields(run, meta);
    let resumed = resume_transient(&next_meta, run, (v, a, att), holder.clone(), grace.clone());
    let (v, a, att) = resume_stalled(
        &next_meta,
        run,
        (resumed.verdict, resumed.answer, resumed.attempts),
        holder,
        grace,
    );
    sync_agy_account_fields(run, meta);
    (v, a, att)
}

fn sync_agy_account_fields(run: &Path, meta: &mut Value) {
    let disk = json(run.join("meta.json"));
    if !disk.is_object() {
        return;
    }
    for key in [
        "agyAccount",
        "agyAccountSwitch",
        "agyHandoff",
        "agyModelFallback",
        "agy404AutoRecovered",
        "agy404AutoRecovery",
        "reviewAgyAccount",
        "reviewAgyAccountSwitch",
    ] {
        let v = &disk[key];
        if !v.is_null() && !v.as_str().is_some_and(str::is_empty) {
            meta[key] = v.clone();
        }
    }
}
fn append_prepare_notice(run: &Path, line: &str) {
    let _ = append(run.join("prepare-notices.txt"), &format!("{line}\n"));
}

fn prepare_run_in_supervisor(run: &Path, meta: &mut Value) -> Res<()> {
    // 1. Deferred fork session copy (moved out of foreground `reply`).
    if meta["pendingFork"].is_object() {
        let source = PathBuf::from(s(&meta["pendingFork"], "source"));
        let target = PathBuf::from(s(&meta["pendingFork"], "target"));
        if !source.is_file() {
            return Err(format!("missing parent session: {}", source.display()));
        }
        if let Some(dir) = target.parent() {
            fs::create_dir_all(dir)
                .map_err(|e| format!("failed to create directory {}: {e}", dir.display()))?;
        }
        fs::copy(&source, &target).map_err(|e| {
            format!(
                "failed to copy {} -> {}: {e}",
                source.display(),
                target.display()
            )
        })?;
        let beside = |path: &Path| {
            let mut name = path.as_os_str().to_owned();
            name.push(".progress.jsonl");
            PathBuf::from(name)
        };
        let beside_src = beside(&source);
        if beside_src.is_file() {
            let beside_dst = beside(&target);
            fs::copy(&beside_src, &beside_dst).map_err(|e| {
                format!(
                    "failed to copy {} -> {}: {e}",
                    beside_src.display(),
                    beside_dst.display()
                )
            })?;
        }
        if let Some(obj) = meta.as_object_mut() {
            obj.remove("pendingFork");
        }
    }

    // 2. Deferred `reply` Auto / Agent baseline sync (moved out of foreground `reply`).
    if meta["pendingSync"].is_object() {
        let mode_str = s(&meta["pendingSync"], "mode").to_string();
        let parent_dir = PathBuf::from(s(&meta["pendingSync"], "parentDir"));
        let mode = match mode_str.as_str() {
            "agent" => worktree::SyncMode::Agent,
            "strict" => worktree::SyncMode::Strict,
            _ => worktree::SyncMode::Auto,
        };
        let parent_meta = json(parent_dir.join("meta.json"));
        let report = worktree::sync_with_mode(&parent_dir, &parent_meta, mode)?;
        let prompt_path = run.join("prompt.md");
        let prompt_text = read(&prompt_path);
        let (notices, updated_prompt) = worktree::format_sync_feedback(mode, &report, &prompt_text);
        for notice in notices {
            append_prepare_notice(run, &notice);
        }
        if report.synced {
            let prompt_with_nl = if updated_prompt.ends_with('\n') {
                updated_prompt
            } else {
                format!("{updated_prompt}\n")
            };
            write(&prompt_path, &prompt_with_nl)?;

            let mut sync_doc = json!({
                "paths": report.paths,
                "conflicts": report.conflicts,
                "mode": mode_str,
                "baseHead": report.base_head,
            });
            if !report.gitlink_mainline.is_empty() {
                sync_doc["gitlinkMainline"] = json!(report.gitlink_mainline);
            }
            if !report.regenerate_paths.is_empty() {
                sync_doc["regeneratePaths"] = json!(report.regenerate_paths);
                if !report.generate_command.is_empty() {
                    sync_doc["generateCommand"] = json!(report.generate_command);
                }
            }
            write_json(run.join("sync.json"), &sync_doc)?;
            if !report.base_tree.is_empty() {
                meta["chainBase"] = json!(report.base_tree);
            }
            if !report.base_head.is_empty() {
                meta["netBase"] = json!(report.base_head);
            }
            if let Some(commit) = &report.base_commit {
                if !commit.is_empty() {
                    write(run.join("worktree-base-commit"), commit)?;
                    crate::refs::pin_slot(run, meta, "worktree-base", commit);
                }
            }
            let synced_base = json(parent_dir.join(".sync-base"));
            if !s(&synced_base, "tree").is_empty() {
                meta["appliedBase"] = synced_base;
            }
            let refreshed_parent = json(parent_dir.join("meta.json"));
            if b(&refreshed_parent, "netBaseRebased") {
                meta["netBaseRebased"] = json!(true);
                if !s(&refreshed_parent, "netBaseTree").is_empty() {
                    meta["netBaseTree"] = refreshed_parent["netBaseTree"].clone();
                }
            }
        } else if mode != worktree::SyncMode::Auto {
            let prompt_with_nl = if updated_prompt.ends_with('\n') {
                updated_prompt
            } else {
                format!("{updated_prompt}\n")
            };
            write(&prompt_path, &prompt_with_nl)?;
        }
        if let Some(obj) = meta.as_object_mut() {
            obj.remove("pendingSync");
        }
    }

    // 3. Deferred `numbers_taken`, `changes::snapshot`, `source_watch::baseline`, `refs::pin_run`.
    if b(meta, "pendingPrepare") {
        if cfg!(debug_assertions) && std::env::var("DELEGATE_TEST_FAIL_PREPARE").as_deref() == Ok("1") {
            return Err("injected prepare failure".into());
        }
        let mode = s(meta, "mode").to_string();
        if mode != "read-only" && meta["worktree"].is_object() {
            let taken = crate::worktree::numbers_taken(
                Path::new(s(&meta["worktree"], "source")),
                Path::new(s(&meta["worktree"], "path")),
            );
            if !taken.is_empty() {
                let list = taken
                    .iter()
                    .map(|(directory, prefix, owner)| format!("{directory} {prefix} ({owner})"))
                    .collect::<Vec<_>>()
                    .join("、");
                let prompt_path = run.join("prompt.md");
                let mut text = read(&prompt_path);
                text.push_str(&format!(
                    "\n\n未提交的编号文件已占用这些编号，你的工作区里看不到；在同目录新增编号文件时用更大的编号 / Numbered files not yet committed hold these numbers and are not in your worktree; number new files in those directories above them: {list}\n"
                ));
                write(&prompt_path, &text)?;
                append_prepare_notice(run, &format!("delegate: 已占用编号 {list}"));
            }
        }

        let mut is_new_tree = false;
        if meta["worktree"]["in"].is_null() {
            let run_id = run.file_name().unwrap_or_default().to_string_lossy();
            let claimed_slot = b(&meta["worktree"], "pooled")
                && s(&meta["worktree"], "claimedBy") == run_id;
            let wt_path = PathBuf::from(s(&meta["worktree"], "path"));
            let new_tree = meta["worktree"].is_object()
                && (claimed_slot || !wt_path.exists());
            is_new_tree = new_tree;
            let snap_top = if meta["worktree"].is_object() {
                if wt_path.exists() && !claimed_slot {
                    Some(wt_path.clone())
                } else {
                    Some(PathBuf::from(s(&meta["worktree"], "source")))
                }
            } else {
                git_top_fast(Path::new(s(meta, "workdir")))
            };
            let exclude = strings(&meta["snapshotExclude"]);
            let mut base = snap_top
                .as_deref()
                .and_then(|p| changes::snapshot(p, run, &exclude));
            if meta["worktree"].is_object() && base.is_none() {
                return Err(format!(
                    "cannot snapshot {} for the worktree",
                    s(&meta["worktree"], "source")
                ));
            }
            if new_tree {
                if let Some(v) = &mut base {
                    v["large"] = json!({});
                    v["submodules"] = json!({});
                }
            }
            if s(meta, "chainBase").is_empty() {
                if let Some(tree_sha) = base.as_ref().map(|x| s(x, "tree")).filter(|x| !x.is_empty()) {
                    meta["chainBase"] = json!(tree_sha);
                }
            }
            meta["base"] = base.unwrap_or(Value::Null);
            if new_tree {
                meta["top"] = json!(wt_path);
            } else if let Some(st) = snap_top {
                if meta["top"].is_null() {
                    meta["top"] = json!(st);
                }
            }
        }

        if meta["worktree"].is_object() {
            let source = PathBuf::from(s(&meta["worktree"], "source"));
            meta["sourceStatusBaseline"] = crate::source_watch::baseline(&source)?;
            let refresh_net_base = s(meta, "netBase").is_empty()
                || (is_new_tree
                    && (b(meta, "scoutFirst")
                        || b(meta, "scoutReply")
                        || !s(meta, "mapSource").is_empty()));
            if refresh_net_base {
                if let Ok(head) = git_text(&source, &["rev-parse", "-q", "--verify", "HEAD^{commit}"]) {
                    if !head.is_empty() {
                        meta["netBase"] = json!(head);
                    }
                }
            }
        }

        // Compare scout-recorded file blobs against the writer's freshly snapped baseline tree.
        // Never drop the map on drift; append one factual line to the end of the scout note in prompt.md.
        // Reused scout map (`--map <run|file>`): compare `mapBaseCommit..` writer baseline
        // on paths mentioned in the map, and append a drift warning below the map only if drifted.
        if !s(meta, "mapSource").is_empty() {
            let map_text = read(run.join("scout-map.md"));
            let map_base = s(meta, "mapBaseCommit").to_string();
            let writer_tree = s(&meta["base"], "tree").to_string();
            let source_root = {
                let src = s(&meta["worktree"], "source");
                if !src.is_empty() {
                    PathBuf::from(src)
                } else {
                    let wd = PathBuf::from(s(meta, "workdir"));
                    git_top_fast(&wd).unwrap_or(wd)
                }
            };
            let writer_head = {
                let bh = s(&meta["base"], "head");
                if !bh.is_empty() {
                    bh.to_string()
                } else {
                    let nb = s(meta, "netBase");
                    if !nb.is_empty() {
                        nb.to_string()
                    } else {
                        git_text(&source_root, &["rev-parse", "-q", "--verify", "HEAD^{commit}"])
                            .unwrap_or_default()
                    }
                }
            };
            let mut root_bufs: Vec<PathBuf> = Vec::new();
            let wd_buf = PathBuf::from(s(meta, "workdir"));
            let mut candidate_roots: Vec<PathBuf> = vec![source_root.clone(), wd_buf];
            for sr in strings(&meta["scout"]["sourceRoots"]) {
                if !sr.is_empty() {
                    candidate_roots.push(PathBuf::from(sr));
                }
            }
            for p in &candidate_roots {
                if !p.as_os_str().is_empty() {
                    if !root_bufs.contains(p) {
                        root_bufs.push(p.clone());
                    }
                    if let Ok(canon) = fs::canonicalize(p) {
                        if !root_bufs.contains(&canon) {
                            root_bufs.push(canon);
                        }
                    }
                }
            }
            let strip_roots: Vec<&Path> = root_bufs.iter().map(PathBuf::as_path).collect();
            let drift = crate::scout_first::detect_map_drift(
                &source_root,
                &map_text,
                &strip_roots,
                &map_base,
                &writer_tree,
                &writer_head,
            );
            meta["mapDriftedFiles"] = json!(&drift.drifted_files);
            if meta["scout"].is_object() {
                meta["scout"]["pathsTotal"] = json!(drift.mentioned_paths.len());
                meta["scout"]["driftedPaths"] = json!(&drift.drifted_files);
                if !drift.commits.is_empty() {
                    meta["scout"]["driftedCommits"] = json!(&drift.commits);
                }
            }
            if let Some(drift_note) =
                crate::scout_first::format_map_drift_note(&drift.drifted_files, &drift.commits)
            {
                let prompt_path = run.join("prompt.md");
                let prompt_text = read(&prompt_path);
                let map_end = meta["scoutMapEnd"].as_u64().map(|v| v as usize);
                let (updated, delta) =
                    crate::scout_first::insert_note_at(&prompt_text, map_end, &drift_note);
                if delta > 0 {
                    write(&prompt_path, &updated)?;
                    if let Some(end) = map_end {
                        meta["scoutMapEnd"] = json!(end + delta);
                    }
                    if let Some(ulen) = meta["userPromptLen"].as_u64() {
                        meta["userPromptLen"] = json!(ulen + delta as u64);
                    }
                }
            }
        } else if meta["scout"].is_object() && s(&meta["scout"], "status") == "accepted" {
            let scout_blobs: std::collections::BTreeMap<String, String> = meta["scout"]["blobs"]
                .as_object()
                .map(|obj| {
                    obj.iter()
                        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                        .collect()
                })
                .unwrap_or_default();
            if !scout_blobs.is_empty() {
                let writer_tree = s(&meta["base"], "tree").to_string();
                let source_root = {
                    let src = s(&meta["worktree"], "source");
                    if !src.is_empty() {
                        PathBuf::from(src)
                    } else {
                        PathBuf::from(s(meta, "workdir"))
                    }
                };
                let changed = if !writer_tree.is_empty() && source_root.is_dir() {
                    crate::scout_first::TreeSource::GitTree {
                        repo: &source_root,
                        tree: &writer_tree,
                    }
                    .diff_blobs(&scout_blobs)
                } else {
                    crate::scout_first::TreeSource::Dir(&source_root).diff_blobs(&scout_blobs)
                };
                if !changed.is_empty() {
                    meta["scout"]["changedPaths"] = json!(&changed);
                    if let Some(note_line) =
                        crate::scout_first::format_changed_paths_note(&changed)
                    {
                        let prompt_path = run.join("prompt.md");
                        let prompt_text = read(&prompt_path);
                        let map_end = meta["scoutMapEnd"].as_u64().map(|v| v as usize);
                        let (updated, delta) =
                            crate::scout_first::insert_note_at(&prompt_text, map_end, &note_line);
                        if delta > 0 {
                            write(&prompt_path, &updated)?;
                            if let Some(end) = map_end {
                                meta["scoutMapEnd"] = json!(end + delta);
                            }
                            if let Some(ulen) = meta["userPromptLen"].as_u64() {
                                meta["userPromptLen"] = json!(ulen + delta as u64);
                            }
                        }
                    }
                }
            }
        }

        meta["phase"] = json!("running");
        if let Some(obj) = meta.as_object_mut() {
            obj.remove("pendingPrepare");
            obj.remove("newTree");
        }
        write_meta_preserving_caller(run, meta)?;
        if run.join("worktree-base-commit").is_file() {
            let commit = read(run.join("worktree-base-commit"));
            let commit = commit.trim();
            if !commit.is_empty() {
                crate::refs::pin_slot(run, meta, "worktree-base", commit);
            }
        }
        crate::refs::pin_run(run, meta);
        crate::index::upsert_run(run);
        crate::board::refresh_for_run(run);
        runs::prune();
    }
    Ok(())
}

fn stop_scout_run(scout_dir: &Path) {
    if !scout_dir.is_dir() {
        return;
    }
    if runs::active(&runs::state(scout_dir)) || runs::supervisor_alive(scout_dir) {
        let pid = read(scout_dir.join("pid")).trim().parse::<i32>().unwrap_or(0);
        if pid > 0 {
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
        }
    }
}

pub(crate) fn mark_scout_consumed(scout_dir: &Path) {
    mark_scout_consumed_by(scout_dir, None, false);
}

pub(crate) fn mark_scout_consumed_by(
    scout_dir: &Path,
    writer_id: Option<&str>,
    adopted: bool,
) {
    if !scout_dir.is_dir() {
        return;
    }
    let meta_path = scout_dir.join("meta.json");
    if meta_path.is_file() && !crate::archive::is_record(scout_dir) {
        let mut smeta = json(&meta_path);
        if smeta.is_object() {
            let now = iso();
            let mut changed = false;
            if s(&smeta, "repliedAt").trim().is_empty() {
                smeta["repliedAt"] = json!(&now);
                changed = true;
            }
            if s(&smeta, "resultReadAt").trim().is_empty() {
                smeta["resultReadAt"] = json!(&now);
                changed = true;
            }
            if adopted {
                let wid = writer_id.unwrap_or("").trim();
                if !wid.is_empty() && s(&smeta, "scoutAdoptedBy").trim() != wid {
                    smeta["scoutAdoptedBy"] = json!(wid);
                    changed = true;
                } else if wid.is_empty() && s(&smeta, "scoutAdoptedBy").trim().is_empty() {
                    smeta["scoutAdoptedBy"] = json!("writer");
                    changed = true;
                }
                if s(&smeta, "scoutAdoptedAt").trim().is_empty() {
                    smeta["scoutAdoptedAt"] = json!(&now);
                    changed = true;
                }
            }
            if changed {
                let _ = write_json(&meta_path, &smeta);
            }
            if adopted {
                let sum_path = scout_dir.join("summary.json");
                if sum_path.is_file() {
                    let mut ssum = json(&sum_path);
                    if let Some(obj) = ssum.as_object_mut() {
                        let mut sum_changed = obj.remove("question").is_some();
                        if !b(&Value::Object(obj.clone()), "scoutAdopted") {
                            obj.insert("scoutAdopted".into(), json!(true));
                            sum_changed = true;
                        }
                        if let Some(wid) = writer_id.filter(|w| !w.trim().is_empty()) {
                            obj.insert("scoutAdoptedBy".into(), json!(wid));
                            sum_changed = true;
                        }
                        if sum_changed {
                            let _ = write_json(&sum_path, &ssum);
                        }
                    }
                }
            }
            touch(scout_dir.join(".delivered"));
            crate::index::upsert_run(scout_dir);
        }
    } else {
        touch(scout_dir.join(".delivered"));
        crate::mark_result_read(scout_dir);
    }
    let smeta = json(&meta_path);
    crate::events::mark_run_read(&crate::events::run_id_for(scout_dir, &smeta));
    if adopted {
        crate::work::on_scout_adopted(scout_dir, writer_id);
    }
    crate::board::refresh_for_run(scout_dir);
}

fn emit_scout_map_dropped(
    run: &Path,
    meta: &Value,
    scout_id: &str,
    code: &str,
    reason: &str,
    details: &[String],
) {
    let mut ev_log = json!({
        "e": "scout_map_dropped",
        "scoutRun": scout_id,
        "code": code,
        "reason": reason,
    });
    let mut ev_global = json!({
        "scoutRun": scout_id,
        "code": code,
        "reason": reason,
    });
    if !details.is_empty() {
        ev_log["details"] = json!(details);
        ev_global["details"] = json!(details);
    }
    log_event(run, ev_log);
    crate::events::emit(
        &crate::events::run_id_for(run, meta),
        &crate::events::repo_for_meta(meta),
        "scout_map_dropped",
        ev_global,
    );
}

fn apply_scout_summary(meta: &Value, sum: &mut Value) {
    let map_source = s(meta, "mapSource");
    if !map_source.is_empty() {
        sum["mapSource"] = json!(map_source);
    }
    let map_base = s(meta, "mapBaseCommit");
    if !map_base.is_empty() {
        sum["mapBaseCommit"] = json!(map_base);
    }
    if meta["mapDriftedFiles"].is_array() {
        sum["mapDriftedFiles"] = meta["mapDriftedFiles"].clone();
    }
    let scout = &meta["scout"];
    if !scout.is_object() {
        let sr = s(meta, "scoutRun");
        if !sr.is_empty() {
            sum["scoutRun"] = json!(sr);
        }
        return;
    }
    let sr = {
        let r = s(scout, "run");
        if !r.is_empty() {
            r
        } else {
            s(meta, "scoutRun")
        }
    };
    if !sr.is_empty() {
        sum["scoutRun"] = json!(sr);
    }
    if scout["tokens"].as_object().is_some_and(|o| !o.is_empty()) {
        sum["scoutTokens"] = scout["tokens"].clone();
    }
    let st = s(scout, "status");
    if !st.is_empty() {
        sum["scoutMapStatus"] = json!(st);
    }
    let reason = s(scout, "dropReason");
    if !reason.is_empty() {
        sum["scoutMapDropReason"] = json!(reason);
    }
    if scout["dropDetails"]
        .as_array()
        .is_some_and(|a| !a.is_empty())
    {
        sum["scoutMapDropDetails"] = scout["dropDetails"].clone();
    }
    if let Some(bad) = scout["badAnchors"].as_u64() {
        sum["scoutBadAnchors"] = json!(bad);
    }
    if let Some(total) = scout["anchorsTotal"].as_u64() {
        sum["scoutAnchorsTotal"] = json!(total);
    }
    sum["scout"] = scout.clone();
}

/// Settle the result of a waited-upon shared `--map <active-scout|review>` run once it exits.
/// Never modifies or consumes the shared scout run.
/// Returns `Ok(Some(note))` when the shared map is valid and adopted;
/// returns `Ok(None)` when the write run has been fail-closed (`state = "failed"`) per P7.
fn settle_shared_map_wait(
    run: &Path,
    meta: &mut Value,
    scout_dir: &Path,
    scout_id: &str,
    source_repo: &Path,
    phase_start: f64,
) -> Res<Option<String>> {
    let map_source = {
        let ms = s(meta, "mapSource");
        if !ms.is_empty() {
            ms.to_string()
        } else {
            scout_id.to_string()
        }
    };
    let scout_read_dir = if scout_dir.is_dir() {
        scout_dir.to_path_buf()
    } else {
        let archived = cache_dir().join("archive").join(scout_id).join("record");
        if archived.is_dir() {
            archived
        } else {
            scout_dir.to_path_buf()
        }
    };
    let scout_state = runs::state(&scout_read_dir);
    let scout_meta = json(scout_read_dir.join("meta.json"));
    let scout_sum = json(scout_read_dir.join("summary.json"));
    let scout_result = read(scout_read_dir.join("result.md"));
    let scout_policy_refused = b(&scout_sum, "policyRefused")
        || b(&scout_sum, "policyRefusal")
        || crate::agy::is_policy_refusal(&scout_result);

    if !["answered", "delivered"].contains(&scout_state.as_str())
        || scout_result.trim().is_empty()
        || scout_policy_refused
    {
        let err_msg = if scout_policy_refused {
            format!("共享地图来源 {map_source} 被内容策略拦截，无法复用")
        } else if !["answered", "delivered"].contains(&scout_state.as_str()) {
            format!("共享地图来源 {map_source} 未正常完成（状态：{scout_state}），无法复用")
        } else {
            format!("共享地图来源 {map_source} 未产出有效结果（result.md 为空），无法复用")
        };
        let _ = crate::pending_reply::close_scouting_channel(run);
        let _ = fs::remove_file(run.join(".scouting"));
        meta["phase"] = json!("finished");
        meta["scout"] = json!({
            "run": scout_id,
            "status": "failed",
            "reused": true,
            "mapSource": map_source,
            "mapSourceKind": "run",
            "error": err_msg,
        });
        write_meta_preserving_caller(run, meta)?;
        let mut sum = json!({
            "state": "failed",
            "error": err_msg,
            "elapsedSeconds": (epoch() - phase_start).max(0.0) as i64,
            "turns": 0,
            "files": [],
        });
        apply_scout_summary(meta, &mut sum);
        finish_run(run, sum, 1)?;
        return Ok(None);
    }

    write(run.join("scout-map.md"), &scout_result)?;
    let map_base = crate::scout_first::resolve_map_base_commit(
        &scout_read_dir,
        None,
        &scout_meta,
        source_repo.is_dir().then_some(source_repo),
    );
    if !map_base.is_empty() {
        meta["mapBaseCommit"] = json!(&map_base);
    }
    let mut source_roots = strings(&meta["scout"]["sourceRoots"]);
    for root in crate::scout_first::collect_map_source_roots(&scout_meta) {
        if !root.is_empty() && !source_roots.contains(&root) {
            source_roots.push(root);
        }
    }
    let map_abs = run
        .join("scout-map.md")
        .canonicalize()
        .unwrap_or_else(|_| run.join("scout-map.md"));
    let mut scout_doc = json!({
        "run": scout_id,
        "status": "accepted",
        "reused": true,
        "mapSource": map_source,
        "mapSourceKind": "run",
        "mapPath": map_abs,
    });
    if !map_base.is_empty() {
        scout_doc["mapBaseCommit"] = json!(&map_base);
    }
    if !source_roots.is_empty() {
        scout_doc["sourceRoots"] = json!(source_roots);
    }
    meta["scout"] = scout_doc;
    Ok(Some(scout_result.trim().to_string()))
}

/// Execute the scouting phase for a two-step write run (or shared `--map <active-run>` wait):
/// wait for the read-only scout run, loosely scan paths & record git blob SHAs against the
/// scout's own snapshot tree (before marking scout consumed), save `scout-map.md`, enter
/// `question` state when scout asks the controller to decide, or transition to writer admission.
/// For shared `--map` waits (`meta["mapSource"]` non-empty), never stop or consume the shared
/// scout run, and fail-closed per P7 if the shared scout fails, stops, or yields no valid result.
/// Returns `Ok(Some(()))` if the write run has already finished (stopped, failed, or question);
/// returns `Ok(None)` to proceed with writer execution.
fn run_scout_phase(run: &Path, meta: &mut Value) -> Res<Option<()>> {
    let phase_start = epoch();
    let scout_dir = PathBuf::from(s(meta, "scoutRunDir"));
    let scout_id = s(meta, "scoutRun").to_string();
    let is_shared_map = !s(meta, "mapSource").is_empty();

    while runs::active(&runs::state(&scout_dir)) {
        if lane::stopped() {
            if !is_shared_map {
                stop_scout_run(&scout_dir);
            }
            let _ = crate::pending_reply::close_scouting_channel(run);
            let _ = fs::remove_file(run.join(".scouting"));
            let mut sum = json!({"state":"stopped","scoutRun":scout_id});
            apply_scout_summary(meta, &mut sum);
            finish_run(run, sum, 1)?;
            return Ok(Some(()));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if lane::stopped() {
        let _ = crate::pending_reply::close_scouting_channel(run);
        let _ = fs::remove_file(run.join(".scouting"));
        let mut sum = json!({"state":"stopped","scoutRun":scout_id});
        apply_scout_summary(meta, &mut sum);
        finish_run(run, sum, 1)?;
        return Ok(Some(()));
    }

    let source_repo = {
        let src = s(&meta["worktree"], "source");
        if !src.is_empty() {
            PathBuf::from(src)
        } else {
            PathBuf::from(s(meta, "workdir"))
        }
    };

    let prompt_md = read(run.join("prompt.md"));
    let split = meta["scoutPromptSplit"]
        .as_u64()
        .map(|v| v as usize)
        .filter(|&n| n <= prompt_md.len() && prompt_md.is_char_boundary(n));
    let orig_brief_owned = if let Some(idx) = split {
        prompt_md[..idx].to_string()
    } else {
        read(run.join("raw-brief.md"))
    };
    let mut accepted_note: Option<String> = None;

    if is_shared_map {
        match settle_shared_map_wait(run, meta, &scout_dir, &scout_id, &source_repo, phase_start)? {
            Some(note) => accepted_note = Some(note),
            None => return Ok(Some(())),
        }
    } else {
        // Read scout artifacts and inspect its own snapshot tree BEFORE calling `mark_scout_consumed`,
        // so concurrent GC cannot reclaim the scout worktree while we read files/blobs from it.
        let scout_state = runs::state(&scout_dir);
        let scout_meta = json(scout_dir.join("meta.json"));
        let scout_sum = json(scout_dir.join("summary.json"));
        let scout_result = read(scout_dir.join("result.md"));
        let scout_tokens = if scout_sum["tokens"]
            .as_object()
            .is_some_and(|o| !o.is_empty())
        {
            scout_sum["tokens"].clone()
        } else {
            Value::Null
        };
        if !scout_result.trim().is_empty() {
            let _ = write(run.join("scout-map.md"), &scout_result);
        }

        let scout_wt = PathBuf::from(s(&scout_meta["worktree"], "path"));
        let scout_tree = s(&scout_meta["base"], "tree").to_string();
        let tree_source = if !scout_wt.as_os_str().is_empty() && scout_wt.is_dir() {
            crate::scout_first::TreeSource::Dir(&scout_wt)
        } else if !scout_tree.is_empty() && source_repo.is_dir() {
            crate::scout_first::TreeSource::GitTree {
                repo: &source_repo,
                tree: &scout_tree,
            }
        } else {
            crate::scout_first::TreeSource::Dir(&source_repo)
        };

        let mut root_bufs: Vec<PathBuf> = Vec::new();
        for p in [&scout_wt, &source_repo] {
            if !p.as_os_str().is_empty() {
                if !root_bufs.contains(p) {
                    root_bufs.push(p.clone());
                }
                if let Ok(canon) = fs::canonicalize(p) {
                    if !root_bufs.contains(&canon) {
                        root_bufs.push(canon);
                    }
                }
            }
        }
        let strip_roots: Vec<&Path> = root_bufs.iter().map(PathBuf::as_path).collect();

        let scout_policy_refused =
            b(&scout_sum, "policyRefused") || b(&scout_sum, "policyRefusal");
        if !["answered", "delivered"].contains(&scout_state.as_str())
            || scout_result.trim().is_empty()
            || scout_policy_refused
        {
            mark_scout_consumed(&scout_dir);
            let (code, reason) = if scout_policy_refused {
                ("policy_refusal", "探路被内容策略拦截".to_string())
            } else if !["answered", "delivered"].contains(&scout_state.as_str()) {
                ("scout_failed", format!("探路失败（{scout_state}）"))
            } else {
                ("empty_map", "探路输出为空".to_string())
            };
            emit_scout_map_dropped(run, meta, &scout_id, code, &reason, &[]);
            meta["scout"] = json!({
                "run": scout_id,
                "status": "dropped",
                "dropCode": code,
                "dropReason": reason,
                "dropDetails": [],
                "tokens": scout_tokens,
            });
        } else {
            let brief_has_existing = crate::scout_first::brief_has_existing_paths(
                &orig_brief_owned,
                &tree_source,
                &strip_roots,
            );
            let outcome = crate::scout_first::evaluate_map(
                &scout_result,
                &tree_source,
                &strip_roots,
                brief_has_existing,
            );
            let writer_run_id = crate::events::run_id_for(run, meta);
            match outcome {
                crate::scout_first::MapOutcome::Dropped {
                    code,
                    reason,
                    details,
                    blobs,
                } => {
                    mark_scout_consumed(&scout_dir);
                    emit_scout_map_dropped(run, meta, &scout_id, code, &reason, &details);
                    meta["scout"] = json!({
                        "run": scout_id,
                        "status": "dropped",
                        "dropCode": code,
                        "dropReason": reason,
                        "dropDetails": details,
                        "blobs": blobs,
                        "tokens": scout_tokens,
                    });
                }
                crate::scout_first::MapOutcome::Accepted {
                    note,
                    is_question,
                    check,
                } => {
                    let will_ask = is_question || b(&scout_sum, "question");
                    mark_scout_consumed_by(
                        &scout_dir,
                        (!writer_run_id.is_empty()).then_some(writer_run_id.as_str()),
                        !will_ask,
                    );
                    let map_abs = run
                        .join("scout-map.md")
                        .canonicalize()
                        .unwrap_or_else(|_| run.join("scout-map.md"));
                    let paths_total = check.existing_paths.len() + check.missing_paths.len();
                    let mut scout_doc = json!({
                        "run": scout_id,
                        "status": "accepted",
                        "pathsTotal": paths_total,
                        "existingPaths": check.existing_paths.len(),
                        "blobs": check.blobs,
                        "tokens": scout_tokens,
                        "mapPath": map_abs,
                    });
                    if !check.missing_paths.is_empty() {
                        scout_doc["missingPaths"] = json!(check.missing_paths);
                    }
                    meta["scout"] = scout_doc;
                    if will_ask {
                        let run_id = crate::events::run_id_for(run, meta);
                        meta["scoutQuestion"] = json!(true);
                        meta["scoutNote"] = json!(&note);
                        meta["scoutMapPath"] = json!(&map_abs);
                        meta["phase"] = json!("finished");
                        write_meta_preserving_caller(run, meta)?;
                        let q_text = format!(
                            "{}\n\n回复后起写手：delegate reply {run_id} \"<修正或决定>\"\n",
                            note.trim()
                        );
                        write(run.join("result.md"), &q_text)?;
                        let _ = crate::pending_reply::close_scouting_channel(run);
                        let mut sum = json!({
                            "state": "answered",
                            "question": true,
                            "scoutQuestion": true,
                            "elapsedSeconds": (epoch() - phase_start).max(0.0) as i64,
                            "turns": 0,
                            "files": [],
                            "preEditSteps": 0,
                        });
                        apply_scout_summary(meta, &mut sum);
                        crate::lane::save_priority(run)?;
                        crate::card::generate_and_save(run, meta, &mut sum);
                        finish_run(run, sum, 0)?;
                        return Ok(Some(()));
                    }
                    accepted_note = Some(note);
                }
            }
        }
    }

    let scouting_appends = crate::pending_reply::take_scouting_appends(run, true)?;
    let append_block = if scouting_appends.is_empty() {
        None
    } else {
        Some(crate::pending_reply::format_scouting_appends(
            &scouting_appends,
        ))
    };
    if let Some(note) = accepted_note {
        let (mut composed, map_end) = if let Some(idx) = split {
            crate::scout_first::build_writer_brief_with_end(&prompt_md[..idx], &note, None)
        } else {
            crate::scout_first::build_writer_brief_with_end(&orig_brief_owned, &note, None)
        };
        if let Some(ref block) = append_block {
            composed.push_str("\n\n");
            composed.push_str(block);
        }
        let suffix_body = split
            .map(|idx| prompt_md[idx..].trim_start_matches('\n'))
            .unwrap_or("");
        let rewritten = if suffix_body.is_empty() {
            format!("{}\n", composed.trim_end_matches('\n'))
        } else {
            format!("{}\n\n{suffix_body}", composed.trim_end_matches('\n'))
        };
        write(run.join("prompt.md"), rewritten)?;
        meta["scoutMapEnd"] = json!(map_end);
        meta["userPromptLen"] = json!(composed.trim_end_matches('\n').len());
    } else if let Some(ref block) = append_block {
        let base_brief = orig_brief_owned.trim_end_matches('\n');
        let composed = if base_brief.is_empty() {
            block.clone()
        } else {
            format!("{base_brief}\n\n{block}")
        };
        let suffix_body = split
            .map(|idx| prompt_md[idx..].trim_start_matches('\n'))
            .unwrap_or("");
        let rewritten = if suffix_body.is_empty() {
            format!("{}\n", composed.trim_end_matches('\n'))
        } else {
            format!("{}\n\n{suffix_body}", composed.trim_end_matches('\n'))
        };
        write(run.join("prompt.md"), rewritten)?;
        meta["userPromptLen"] = json!(composed.trim_end_matches('\n').len());
    }
    if !scouting_appends.is_empty() {
        let extra_imgs = crate::pending_reply::merged_images(&scouting_appends);
        if !extra_imgs.is_empty() {
            let mut imgs = meta["images"].as_array().cloned().unwrap_or_default();
            for img in extra_imgs {
                if !imgs.contains(&img) {
                    imgs.push(img);
                }
            }
            meta["images"] = json!(imgs);
        }
    }

    meta["phase"] = json!("preparing");
    write_meta_preserving_caller(run, meta)?;
    crate::queue::enter(run, meta)?;
    crate::board::refresh_for_run(run);
    if !admit_waiting(run, meta)? {
        let mut sum = json!({"state":"stopped"});
        apply_scout_summary(meta, &mut sum);
        finish_run(run, sum, 1)?;
        return Ok(Some(()));
    }
    Ok(None)
}

fn inner(run: &Path, holder: Arc<AtomicI32>, grace: Arc<Mutex<Option<f64>>>) -> Res<()> {
    let mut meta = json(run.join("meta.json"));
    if !s(&meta, "after").is_empty() {
        return finish_run(
            run,
            json!({"state":"needs-redispatch","error":"--after was removed in 6.22.0; re-dispatch this run"}),
            1,
        );
    }
    if run.join(".scouting").exists() {
        if run_scout_phase(run, &mut meta)?.is_some() {
            return Ok(());
        }
    } else if !s(&meta, "scoutLaunchError").is_empty() && !meta["scout"].is_object() {
        let err = s(&meta, "scoutLaunchError").to_string();
        let reason = format!("探路启动失败（{err}）");
        emit_scout_map_dropped(run, &meta, "", "scout_launch_failed", &reason, &[]);
        meta["scout"] = json!({
            "status": "dropped",
            "dropCode": "scout_launch_failed",
            "dropReason": reason,
            "dropDetails": [],
        });
        let _ = write_meta_preserving_caller(run, &mut meta);
    }
    if run.join(".waiting").exists() {
        if !run.join("queue.json").is_file() {
            crate::queue::enter(run, &mut meta)?;
        }
        crate::board::refresh_for_run(run);
        if !admit_waiting(run, &mut meta)? {
            return finish_run(run, json!({"state":"stopped"}), 1);
        }
    }
    prepare_run_in_supervisor(run, &mut meta)?;
    if meta["worktree"]["in"].is_string() {
        let reconstructed_tree = s(&meta["worktree"], "reconstructedTree").to_string();
        if !reconstructed_tree.is_empty() {
            let reconstructed_base = s(&meta["worktree"], "reconstructedBase").to_string();
            let mut base = json!({
                "tree": reconstructed_tree,
                "large": {},
                "submodules": {},
            });
            if !reconstructed_base.is_empty() {
                base["head"] = json!(reconstructed_base);
            }
            meta["chainBase"] = json!(reconstructed_tree);
            meta["base"] = base;
            write_meta_preserving_caller(run, &mut meta)?;
            crate::refs::pin_run(run, &meta);
        } else {
            let in_run = Path::new(s(&meta["worktree"], "in"));
            let source = Path::new(s(&meta["worktree"], "source"));
            if !source.is_dir() || !source.join(".git").exists() {
                return Err(format!(
                    "--in upstream worktree vanished before snapshot ({}); refusing to fall back to trunk",
                    source.display()
                ));
            }
            let upstream = json(in_run.join("meta.json"));
            let exclude = upstream["snapshotExclude"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let base =
                changes::snapshot(source, run, &exclude).ok_or("cannot snapshot upstream worktree")?;
            meta["chainBase"] = base["tree"].clone();
            meta["base"] = base;
            write_meta_preserving_caller(run, &mut meta)?;
            crate::refs::pin_run(run, &meta);
        }
    }
    let started = epoch();
    let mut setup_error = None;
    let claimed_slot = b(&meta["worktree"], "pooled")
        && s(&meta["worktree"], "claimedBy")
            == run.file_name().unwrap_or_default().to_string_lossy();
    if meta["worktree"].is_object()
        && (claimed_slot || !Path::new(s(&meta["worktree"], "path")).exists())
    {
        setup_error = match worktree::prepare(&meta, run) {
            Ok(error) => error,
            Err(e) => Some(clip(&format!("worktree setup failed: {e}"), 300)),
        };
    }
    if setup_error.is_none() && meta["worktree"].is_object() {
        ensure_worktree_workdir_exists(run, &mut meta)?;
    }
    if setup_error.is_none() {
        crate::deny::prepare(&meta, run)?;
    }
    let (mut verdict, mut answer, mut attempts) = if setup_error.is_none() {
        attempts_from(&meta, run, 1, holder.clone(), grace.clone())
    } else {
        ("failed".into(), String::new(), 0)
    };
    let (mut resumes, mut transient_error, mut auth_failed) = (0i64, String::new(), false);
    let (mut policy_refused, mut policy_rewrite_attempted) = (false, false);
    if setup_error.is_none() {
        sync_agy_account_fields(run, &mut meta);
        let resumed = resume_transient(
            &meta,
            run,
            (verdict, answer, attempts),
            holder.clone(),
            grace.clone(),
        );
        (verdict, answer, attempts) = (resumed.verdict, resumed.answer, resumed.attempts);
        (resumes, transient_error, auth_failed) =
            (resumed.resumes, resumed.error, resumed.auth_failed);
        sync_agy_account_fields(run, &mut meta);
        (verdict, answer, attempts) = try_agy_model_missing_fresh_retry(
            &mut meta,
            run,
            (verdict, answer, attempts),
            holder.clone(),
            grace.clone(),
        );
        sync_agy_account_fields(run, &mut meta);
        (verdict, answer, attempts) = try_agy_exhaustion_handoff(
            &mut meta,
            run,
            (verdict, answer, attempts),
            None,
            holder.clone(),
            grace.clone(),
        );
        sync_agy_account_fields(run, &mut meta);
        (verdict, answer, attempts) = try_agy_404_auto_retry(
            &mut meta,
            run,
            (verdict, answer, attempts),
            None,
            holder.clone(),
            grace.clone(),
        );
        sync_agy_account_fields(run, &mut meta);
        (verdict, answer, attempts) = resume_stalled(
            &meta,
            run,
            (verdict, answer, attempts),
            holder.clone(),
            grace.clone(),
        );
        (verdict, answer, attempts) = drain_pi_appends(
            &meta,
            run,
            (verdict, answer, attempts),
            holder.clone(),
            grace.clone(),
        );
        sync_agy_account_fields(run, &mut meta);
        let recovered = recover_policy_refusal(
            &meta,
            run,
            (verdict, answer, attempts),
            holder.clone(),
            grace.clone(),
        );
        (verdict, answer, attempts) = (recovered.verdict, recovered.answer, recovered.attempts);
        policy_refused = recovered.refused;
        policy_rewrite_attempted = recovered.rewrite_attempted;
    }
    if setup_error.is_some() || verdict == "ok" || lane::stopped() {
        let _ = crate::pending_reply::close_in_run(run);
    }
    let mut pre = settle_pre_accept(
        &mut meta,
        run,
        &verdict,
        &setup_error,
        holder.clone(),
        &answer,
    );
    if !auth_failed && transient_error.is_empty() && verdict == "failed" {
        if let Some((kind, msg)) = transient::ended_by_kind(run, attempts) {
            if kind != transient::Kind::AuthRefresh {
                transient_error = msg;
            }
        }
    }
    let original_model = model_label(&meta);
    let protected = !pre.sum["protectViolation"].is_null();
    if !lane::stopped()
        && pre.sum["question"].is_null()
        && !transient_error.is_empty()
        && escalate(&mut meta, run, &pre.state, pre.rec.is_some(), &pre.changed, protected)?
    {
        log_event(
            run,
            json!({"e":"escalate","from":original_model,"to":model_label(&meta),"after":pre.state}),
        );
        (verdict, answer, attempts) =
            attempts_from(&meta, run, attempts + 1, holder.clone(), grace.clone());
        pre = settle_pre_accept(
            &mut meta,
            run,
            &verdict,
            &setup_error,
            holder.clone(),
            &answer,
        );
        pre.sum["escalatedFrom"] = json!(original_model);
    }
    let _ = crate::pending_reply::close_in_run(run);
    let PreAccept {
        mut state,
        mut sum,
        mut rec,
        mut changed,
        can_accept,
    } = pre;
    sum["attempts"] = json!(attempts);
    if resumes > 0 {
        sum["resumes"] = json!(resumes);
    }
    if !transient_error.is_empty() {
        sum["transientError"] = json!(clip(&transient_error, 300));
    }
    if !policy_refused && !answer.trim().is_empty() {
        write(
            run.join("result.md"),
            format!("{}\n", answer.trim_end_matches('\n')),
        )?;
    }
    sync_agy_account_fields(run, &mut meta);
    crate::review::run_accept_and_review(
        &mut meta,
        run,
        can_accept,
        &mut state,
        &mut sum,
        &mut rec,
        &mut changed,
        &mut answer,
        &mut attempts,
        &mut policy_refused,
        &mut policy_rewrite_attempted,
        holder.clone(),
        grace.clone(),
    )?;
    finalize_post_accept(&meta, run, &mut state, &mut sum);
    sum["attempts"] = json!(attempts);
    if resumes > 0 {
        sum["resumes"] = json!(resumes);
    }
    if !transient_error.is_empty() {
        sum["transientError"] = json!(clip(&transient_error, 300));
    }
    if !policy_refused && !answer.trim().is_empty() {
        write(
            run.join("result.md"),
            format!("{}\n", answer.trim_end_matches('\n')),
        )?;
    }
    sync_agy_account_fields(run, &mut meta);
    if ["delivered", "answered"].contains(&state.as_str())
        && !s(&meta, "evidenceCommand").is_empty()
    {
        let result = evidence(&meta, run, holder.clone());
        sum["evidence"] = result.clone();
        meta["evidence"] = result;
        let _ = write_meta_preserving_caller(run, &mut meta);
    }
    let evs = runs::events(run);
    let turns = evs
        .iter()
        .filter(|x| s(x, "e") == "turn")
        .collect::<Vec<_>>();
    let mut files = if rec.is_some() {
        changed
    } else {
        evs.iter()
            .filter(|e| ["edit", "write"].contains(&s(e, "e")) && !s(e, "path").is_empty())
            .map(|e| {
                repository_relative(
                    s(e, "path"),
                    if s(&meta, "top").is_empty() {
                        s(&meta, "workdir")
                    } else {
                        s(&meta, "top")
                    },
                )
            })
            .collect::<Vec<_>>()
    };
    files.sort();
    files.dedup();
    if policy_refused {
        sum["policyRefused"] = json!(true);
        if policy_rewrite_attempted {
            sum["policyRewriteAttempted"] = json!(true);
        }
        let fallback = format_policy_refused_result(run, &meta, &files, policy_rewrite_attempted);
        write(run.join("result.md"), &fallback)?;
    } else if policy_rewrite_attempted {
        sum["policyRewriteAttempted"] = json!(true);
    }
    let sessions = evs
        .iter()
        .filter(|x| s(x, "e") == "session" && !s(x, "id").is_empty())
        .collect::<Vec<_>>();
    let session_id = sessions
        .last()
        .map(|last| s(last, "id").to_string())
        .unwrap_or_default();
    if !session_id.is_empty() {
        sum["session"] = json!(&session_id);
    }
    let (tokens, tokens_delta) = compute_tokens_from_events(run, &meta, &evs, &session_id);
    sum["elapsedSeconds"] = json!((epoch() - started) as i64);
    sum["model"] = turns
        .last()
        .map(|x| x["model"].clone())
        .unwrap_or(Value::Null);
    sum["turns"] = json!(turns.len());
    sum["files"] = json!(files);
    if s(&meta, "mode") == "write" {
        sum["preEditSteps"] = json!(crate::scout_first::compute_pre_edit_steps(&evs));
    }
    apply_scout_summary(&meta, &mut sum);
    sum["tokens"] = tokens;
    if let Some(delta) = tokens_delta {
        sum["tokensDelta"] = delta;
    }
    crate::usage::summarize_run_into_summary(run, &meta, &mut sum);
    if lane::queued_seconds(run) >= 1.0 {
        sum["queuedSeconds"] = json!(lane::queued_seconds(run) as i64);
    }
    if let Ok(x) = grace.lock() {
        if let Some(g) = *x {
            sum["graceSeconds"] = json!(g);
        }
    }
    if !["delivered", "answered", "rejected", "stopped", "blocked_mainline"].contains(&state.as_str()) {
        let errors = evs
            .iter()
            .filter(|e| ["turn_error", "tool_error"].contains(&s(e, "e")))
            .map(|e| s(e, "detail"))
            .collect::<Vec<_>>();
        let stderr = read(run.join("stderr.log"));
        let tail = stderr
            .trim()
            .lines()
            .rev()
            .take(3)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("; ");
        let is_agy_run =
            crate::agy::is_agy(s(&meta, "model")) || s(&meta, "agent") == crate::agy::BIN;
        let quota_exhausted = state == "failed"
            && is_agy_run
            && crate::agy_accounts::attempt_quota_exhausted_error(run, attempts).is_some();
        let hint = if auth_failed && state == "failed" {
            "agy 登录失效，`delegate agy account status`".into()
        } else if quota_exhausted {
            "agy 账号额度耗尽，请切换账号（`delegate agy account use <id|auto>`）".into()
        } else {
            match state.as_str() {
                "malformed" => "answer was empty or a leaked tool call".into(),
                "timeout" => format!("{} exceeded {}", s(&meta, "agent"), s(&meta, "timeout")),
                "stalled" => {
                    let reason = json(run.join("stall.json"));
                    if s(&reason, "kind") == "command" {
                        format!(
                            "命令 {} 连续 {} 秒无新动作而停滞",
                            s(&reason, "cmd"),
                            n(&reason, "seconds")
                        )
                    } else {
                        format!("idle：已 {} 秒无新动作而停滞", n(&reason, "seconds"))
                    }
                }
                _ => String::new(),
            }
        };
        let message = [
            setup_error.unwrap_or(hint),
            errors.last().unwrap_or(&"").to_string(),
            tail,
        ]
        .into_iter()
        .filter(|x| !x.is_empty())
        .collect::<Vec<_>>()
        .join("; ");
        if !message.is_empty() {
            sum["error"] = json!(clip(&message, 600));
        }
    }
    let pgid = read(run.join("agent.pid")).trim().parse().unwrap_or(0);
    if b(&sum, "question") {
        crate::lane::save_priority(run)?;
    }
    crate::cleanup::record(run, pgid);
    if pgid > 0 && group_members(pgid) {
        end_group(pgid, 2.0);
    }
    if let Some(cleanup) = crate::cleanup::summary(run) {
        sum["cleanup"] = cleanup;
    }
    let warnings = json(run.join("warnings.json"));
    if warnings.is_array() && !warnings.as_array().unwrap().is_empty() {
        sum["warnings"] = warnings;
    }
    sync_agy_account_fields(run, &mut meta);
    for key in ["agyAccountSwitch", "reviewAgyAccountSwitch"] {
        if meta[key].is_object() {
            sum[key] = meta[key].clone();
        }
    }
    if b(&meta, "agy404AutoRecovered") {
        sum["agy404AutoRecovered"] = json!(true);
        if meta["agy404AutoRecovery"].is_object() {
            sum["agy404AutoRecovery"] = meta["agy404AutoRecovery"].clone();
        }
    }
    worktree::capture_final_entries(&meta, run);
    crate::card::generate_and_save(run, &meta, &mut sum);
    finish_run(
        run,
        sum,
        if ["delivered", "answered"].contains(&state.as_str()) {
            0
        } else {
            1
        },
    )?;
    Ok(())
}
fn admit_waiting(run: &Path, meta: &mut Value) -> Res<bool> {
    let slots = state_dir();
    loop {
        let state_guard = crate::locks::acquire_state(&slots).map_err(|e| e.to_string())?;
        if lane::stopped() {
            return Ok(false);
        }
        let others = launch::active_machine(&slots);
        if let Some(reason) = crate::queue::reason(meta, &others)? {
            crate::queue::update(run, &reason, crate::queue::ahead(meta))?;
        } else {
            if s(meta, "mode") == "write" && !b(meta, "parallel") && !meta["worktree"].is_object() {
                for other in &others {
                    let m = json(other.join("meta.json"));
                    if s(&m, "mode") == "write" && s(&m, "workdir") == s(meta, "workdir") {
                        return Err(format!(
                            "write run {} is still active in {}",
                            other.display(),
                            s(meta, "workdir")
                        ));
                    }
                }
            }
            meta["startedEpoch"] = json!(epoch() as i64);
            meta["startedAt"] = json!(iso());
            write_meta_preserving_caller(run, meta)?;
            let waiting_file = run.join(".waiting");
            fs::remove_file(&waiting_file)
                .map_err(|e| format!("failed to remove {}: {e}", waiting_file.display()))?;
            drop(state_guard);
            // Claim worktree pool slot outside `.state.lock` under `PoolClaim`.
            let origin = PathBuf::from(s(meta, "workdir"));
            let mut wd = origin.clone();
            let mut tree = meta["worktree"].clone();
            let share = strings(&meta["share"]);
            let fallback =
                launch::allocate_tree(&mut tree, &mut wd, &origin, run, s(meta, "mode"), &share);
            if tree.is_object() && s(&meta["worktree"], "path").is_empty() {
                meta["top"] = tree["path"].clone();
            }
            meta["workdir"] = json!(wd);
            meta["worktree"] = tree;
            if let Some(rel) = fallback {
                if s(meta, "workdirFallback").is_empty() {
                    meta["workdirFallback"] = json!(rel);
                }
            }
            write_meta_preserving_caller(run, meta)?;
            crate::events::emit(
                &crate::events::run_id_for(run, meta),
                &crate::events::repo_for_meta(meta),
                "started",
                crate::events::started_payload(meta, true),
            );
            crate::index::upsert_run(run);
            crate::board::refresh_for_run(run);
            crate::eta::record_pred_started(run, meta);
            return Ok(true);
        }
        drop(state_guard);
        // Poll also when memory is the only blocker, or no run is active.
        std::thread::sleep(Duration::from_millis(100));
    }
}
fn ensure_worktree_workdir_exists(run: &Path, meta: &mut Value) -> Res<()> {
    let wt_path_str = s(&meta["worktree"], "path").to_string();
    let wd_str = s(meta, "workdir").to_string();
    if wt_path_str.is_empty() || wd_str.is_empty() {
        return Ok(());
    }
    let wt_path = Path::new(&wt_path_str);
    let wd = Path::new(&wd_str);
    if wd.is_dir() || !wt_path.is_dir() {
        return Ok(());
    }
    let rel = launch::worktree_rel_workdir(wt_path, wd)
        .or_else(|| {
            let src = s(&meta["worktree"], "source");
            let sw = s(&meta["worktree"], "sourceWorkdir");
            (!src.is_empty() && !sw.is_empty())
                .then(|| launch::worktree_rel_workdir(Path::new(src), Path::new(sw)))
                .flatten()
        })
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    meta["workdir"] = json!(wt_path_str);
    if !rel.is_empty() && s(meta, "workdirFallback").is_empty() {
        meta["workdirFallback"] = json!(&rel);
    }
    write_meta_preserving_caller(run, meta)?;
    Ok(())
}

pub fn supervise(run: &Path) -> Res<()> {
    let setup = (|| -> Res<(File, File)> {
        if cfg!(debug_assertions) {
            if let Ok(delay) = std::env::var("DELEGATE_TEST_SUPERVISOR_DELAY") {
                let delay = seconds(&delay)?;
                write(run.join("startup.pid"), std::process::id().to_string())?;
                std::thread::sleep(Duration::from_secs_f64(delay));
            }
        }
        crate::cleanup::probe_systemd();
        let lock_path = run.join("supervisor.lock");
        let life = locked_file(&lock_path, &std::process::id().to_string())?;
        let pid_path = run.join("pid");
        write(&pid_path, std::process::id().to_string())?;
        let signals = lane::supervisor_signal_pipe()
            .map_err(|e| format!("failed to create supervisor signal pipe: {e}"))?;
        Ok((life, signals))
    })();
    let (_life, mut signals) = match setup {
        Ok(pair) => pair,
        Err(e) => {
            let _ = append(run.join("stderr.log"), &format!("supervisor launch error: {e}\n"));
            let _ = crate::launch::fail_launch(run, &e);
            return Err(e);
        }
    };
    let holder = Arc::new(AtomicI32::new(0));
    let grace = Arc::new(Mutex::new(None));
    let h = holder.clone();
    let runpath = run.to_path_buf();
    std::thread::spawn(move || {
        let mut byte = [0];
        if signals.read_exact(&mut byte).is_ok() {
            lane::wake_lane_waiter_after_stop();
            let pid = h.load(Ordering::SeqCst);
            if pid > 0 {
                crate::cleanup::record(&runpath, pid);
                kill_group(pid, 5.0);
            }
            kill_extra_stop_holders(&runpath);
        }
    });
    if let Err(e) = inner(run, holder, grace) {
        let _ = crate::pending_reply::close_in_run(run);
        let _ = append(run.join("stderr.log"), &format!("supervisor error: {e}\n"));
        if !run.join("exit_code").exists() {
            let pgid = read(run.join("agent.pid")).trim().parse().unwrap_or(0);
            crate::cleanup::record(run, pgid);
            if pgid > 0 && group_members(pgid) {
                end_group(pgid, 2.0);
            }
            let mut summary = json!({"state":"failed","error":clip(&e,600)});
            if let Some(cleanup) = crate::cleanup::summary(run) {
                summary["cleanup"] = cleanup;
            }
            let warnings = json(run.join("warnings.json"));
            if warnings.as_array().is_some_and(|items| !items.is_empty()) {
                summary["warnings"] = warnings;
            }
            let _ = finish_run(run, summary, 1);
        }
    }
    Ok(())
}

/// Compute `summary.json["tokens"]` and (for `agy` reply runs continuing the same session)
/// `summary.json["tokensDelta"]`.
///
/// Pi reports per-turn delta usage on each `turn` event, so turns are summed.
/// `agy` reports session-cumulative usage on every `turn` event; when a run spans multiple
/// `agy` sessions (e.g. mid-run account handoff or model escalation), each session's last
/// turn is taken and summed across sessions so no tokens from the earlier session are lost.
fn compute_tokens_from_events(
    run: &Path,
    meta: &Value,
    evs: &[Value],
    session_id: &str,
) -> (Value, Option<Value>) {
    let turns: Vec<&Value> = evs.iter().filter(|x| s(x, "e") == "turn").collect();
    let is_agy_meta = crate::agy::is_agy(s(meta, "model"))
        || turns
            .last()
            .is_some_and(|x| s(x, "provider") == crate::agy::BIN);

    if !is_agy_meta {
        let mut tokens = json!({});
        for key in ["input", "output", "cacheRead"] {
            tokens[key] = json!(turns.iter().map(|x| n(&x["usage"], key)).sum::<i64>());
        }
        return (tokens, None);
    }

    // Group `agy` turns by active session ID in chronological order so each session takes its
    // own last cumulative turn, while any Pi turns (e.g. mixed escalation) are summed directly.
    let mut current_sess = String::new();
    let mut agy_segments: Vec<(String, crate::usage::TokenCounts)> = Vec::new();
    let mut pi_extra = crate::usage::TokenCounts::default();
    for ev in evs {
        match s(ev, "e") {
            "session" => {
                let id = s(ev, "id");
                if !id.is_empty() {
                    current_sess = id.to_string();
                }
            }
            "turn" => {
                let prov = s(ev, "provider");
                let turn_is_agy = prov == crate::agy::BIN || prov.is_empty();
                let tc = crate::usage::TokenCounts::from_json(&ev["usage"]);
                if turn_is_agy {
                    if let Some((_, last_tc)) =
                        agy_segments.iter_mut().rev().find(|(sid, _)| sid == &current_sess)
                    {
                        *last_tc = tc;
                    } else {
                        agy_segments.push((current_sess.clone(), tc));
                    }
                } else {
                    pi_extra.add(tc);
                }
            }
            _ => {}
        }
    }

    let mut total = pi_extra;
    for (_, seg) in &agy_segments {
        total.add(*seg);
    }

    // Subtract ancestor session baseline only for segments matching an ancestor run's session.
    let mut matched_ancestor = false;
    let mut delta_total = pi_extra;
    for (sid, seg) in &agy_segments {
        let lookup_sid = if !sid.is_empty() { sid.as_str() } else { session_id };
        if let Some(pu) = crate::usage::ancestor_session_usage(run, meta, lookup_sid) {
            matched_ancestor = true;
            delta_total.add(seg.sub_clamped(pu));
        } else {
            delta_total.add(*seg);
        }
    }
    let delta = matched_ancestor.then(|| delta_total.to_json());
    (total.to_json(), delta)
}

#[cfg(test)]
fn compute_tokens(
    run: &Path,
    meta: &Value,
    turns: &[&Value],
    session_id: &str,
) -> (Value, Option<Value>) {
    let evs: Vec<Value> = turns.iter().map(|v| (*v).clone()).collect();
    compute_tokens_from_events(run, meta, &evs, session_id)
}

#[cfg(test)]
mod token_tests {
    use super::*;

    #[test]
    fn agy_takes_last_turn_cumulative_and_pi_sums_turns() {
        let dir = std::env::temp_dir().join(format!(
            "delegate-tokens-test-{}-{}",
            std::process::id(),
            now_ns()
        ));
        fs::create_dir_all(&dir).unwrap();
        let t1 = json!({"e":"turn","provider":"agy","usage":{"input":100,"output":20,"cacheRead":47_570_000}});
        let t2 = json!({"e":"turn","provider":"agy","usage":{"input":130,"output":35,"cacheRead":56_680_000}});
        let turns = vec![&t1, &t2];

        let agy_meta = json!({"model":"agy/gemini-4-neon"});
        let (tok, delta) = compute_tokens(&dir, &agy_meta, &turns, "conv-1");
        assert_eq!(tok, json!({"input": 130, "output": 35, "cacheRead": 56_680_000}));
        assert!(delta.is_none());

        let pi_t1 = json!({"e":"turn","provider":"anthropic","usage":{"input":100,"output":20,"cacheRead":500}});
        let pi_t2 = json!({"e":"turn","provider":"anthropic","usage":{"input":80,"output":15,"cacheRead":700}});
        let pi_meta = json!({"model":"anthropic/claude"});
        let (pi_tok, pi_delta) = compute_tokens(&dir, &pi_meta, &[&pi_t1, &pi_t2], "s-1");
        assert_eq!(pi_tok, json!({"input": 180, "output": 35, "cacheRead": 1200}));
        assert!(pi_delta.is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn agy_reply_records_tokens_delta_for_same_session_only() {
        let base = std::env::temp_dir().join(format!(
            "delegate-tokens-delta-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let parent = base.join("run-parent");
        let child = base.join("run-child");
        fs::create_dir_all(&parent).unwrap();
        fs::create_dir_all(&child).unwrap();
        write_json(
            parent.join("summary.json"),
            &json!({"session":"conv-42","tokens":{"input":999,"output":999,"cacheRead":999}}),
        )
        .unwrap();
        // Parent events.jsonl has two cumulative turns; child must subtract parent's LAST turn.
        write(
            parent.join("events.jsonl"),
            format!(
                "{}\n{}\n",
                json!({"e":"turn","provider":"agy","usage":{"input":100,"output":10,"cacheRead":1000}}),
                json!({"e":"turn","provider":"agy","usage":{"input":250,"output":40,"cacheRead":5000}})
            ),
        )
        .unwrap();

        let ct = json!({"e":"turn","provider":"agy","usage":{"input":310,"output":65,"cacheRead":8200}});
        let child_meta = json!({"model":"agy/gemini-4-neon","parent":"run-parent"});
        let (tok, delta) = compute_tokens(&child, &child_meta, &[&ct], "conv-42");
        assert_eq!(tok, json!({"input": 310, "output": 65, "cacheRead": 8200}));
        assert_eq!(
            delta,
            Some(json!({"input": 60, "output": 25, "cacheRead": 3200}))
        );

        // Fresh session (`reply --fresh`) -> different session id -> no subtraction delta.
        let (_, fresh_delta) = compute_tokens(&child, &child_meta, &[&ct], "conv-99");
        assert!(fresh_delta.is_none());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn continuation_with_file_clears_fresh_agy_session() {
        let base = std::env::temp_dir().join(format!(
            "delegate-cont-fresh-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        write(
            base.join("events.jsonl"),
            format!("{}\n", json!({"e":"session","id":"conv-fb-1"})),
        )
        .unwrap();
        let prompt_file = base.join("format-retry-prompt.md");
        write(&prompt_file, "retry\n").unwrap();
        let meta = json!({
            "model": "agy/gemini-4-neon",
            "freshAgySession": true,
            "isReviewer": true
        });
        let next = continuation_with_file(&meta, &base, &prompt_file).expect("continuation meta");
        assert_eq!(s(&next, "fork"), "conv-fb-1");
        assert!(
            next.get("freshAgySession").is_none(),
            "continuation must strip freshAgySession so format-retry stays pinned"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn writer_handoff_prompt_includes_prompt_delivered_appends_verdict_and_modified_index() {
        let base = std::env::temp_dir().join(format!(
            "delegate-handoff-prompt-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let run = base.join("run");
        let workdir = base.join("work");
        fs::create_dir_all(&run).unwrap();
        fs::create_dir_all(&workdir).unwrap();
        git(&workdir, &["init", "-q"]).unwrap();
        git(&workdir, &["config", "user.name", "t"]).unwrap();
        git(&workdir, &["config", "user.email", "t@t"]).unwrap();
        write(workdir.join("src.rs"), "fn main() {}\n").unwrap();
        git(&workdir, &["add", "."]).unwrap();
        git(&workdir, &["commit", "-q", "-m", "init"]).unwrap();
        // Modify tracked file and create untracked file with large body (must NOT inline diff!).
        write(workdir.join("src.rs"), "fn main() { println!(\"UNIQUE_DIFF_BODY_SHOULD_NOT_BE_INLINED\"); }\n").unwrap();
        write(workdir.join("new_file.rs"), "pub fn extra() {}\n").unwrap();

        write(run.join("prompt.md"), "Implement feature XYZ cleanly.\n").unwrap();
        write_json(
            run.join("appends.json"),
            &json!({
                "items": [
                    {
                        "seq": 1,
                        "delivery": "in_run",
                        "message": "Also handle edge case Q.",
                        "queuedAt": "2026-11-27T10:05:00Z",
                        "deliveredAt": "2026-11-27T10:06:00Z"
                    },
                    {
                        "seq": 2,
                        "delivery": "in_run",
                        "message": "Not yet delivered.",
                        "queuedAt": "2026-11-27T10:07:00Z",
                        "deliveredAt": null
                    }
                ]
            }),
        )
        .unwrap();
        let verdict_file = run.join("round-1-verdict.md");
        write(&verdict_file, "REWORK\nFix missing null check in src.rs.\n").unwrap();

        let prompt = build_writer_handoff_prompt(&run, &workdir, Some(&verdict_file));
        assert!(prompt.contains("Implement feature XYZ cleanly."), "{prompt}");
        assert!(prompt.contains("Also handle edge case Q."), "{prompt}");
        assert!(!prompt.contains("Not yet delivered."), "{prompt}");
        assert!(prompt.contains("Fix missing null check in src.rs."), "{prompt}");
        assert!(prompt.contains("`src.rs`"), "{prompt}");
        assert!(prompt.contains("`new_file.rs`"), "{prompt}");
        assert!(prompt.contains("git status") && prompt.contains("git diff"), "{prompt}");
        assert!(
            !prompt.contains("UNIQUE_DIFF_BODY_SHOULD_NOT_BE_INLINED"),
            "handoff prompt must index files rather than inlining full diff"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn compute_tokens_segments_across_agy_sessions_and_preserves_reply_delta() {
        let base = std::env::temp_dir().join(format!(
            "delegate-tokens-seg-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let parent = base.join("run-parent");
        let child = base.join("run-child");
        fs::create_dir_all(&parent).unwrap();
        fs::create_dir_all(&child).unwrap();
        write_json(parent.join("summary.json"), &json!({"session": "conv-1"})).unwrap();
        write(
            parent.join("events.jsonl"),
            format!(
                "{}\n",
                json!({"e":"turn","provider":"agy","usage":{"input":100,"output":20,"cacheRead":1000}})
            ),
        )
        .unwrap();

        // Child continues parent's conv-1 (2 cumulative turns), then hands off to fresh conv-2 (1 turn).
        let evs = vec![
            json!({"e":"session","id":"conv-1","attempt":1}),
            json!({"e":"turn","provider":"agy","usage":{"input":120,"output":25,"cacheRead":1500}}),
            json!({"e":"turn","provider":"agy","usage":{"input":150,"output":35,"cacheRead":2000}}),
            json!({"e":"session","id":"conv-2","attempt":2}),
            json!({"e":"turn","provider":"agy","usage":{"input":60,"output":15,"cacheRead":500}}),
        ];
        let child_meta = json!({"model":"agy/gemini-4-neon","parent":"run-parent"});
        let (tok, delta) = compute_tokens_from_events(&child, &child_meta, &evs, "conv-2");
        // Total = last(conv-1) {150,35,2000} + last(conv-2) {60,15,500} = {210,50,2500}
        assert_eq!(tok, json!({"input": 210, "output": 50, "cacheRead": 2500}));
        // Delta = (last(conv-1) - parent(conv-1)) {50,15,1000} + last(conv-2) {60,15,500} = {110,30,1500}
        assert_eq!(
            delta,
            Some(json!({"input": 110, "output": 30, "cacheRead": 1500}))
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn escalate_sets_fresh_agy_session_and_clears_stale_account_and_switch() {
        let base = std::env::temp_dir().join(format!(
            "delegate-escalate-fresh-{}-{}",
            std::process::id(),
            now_ns()
        ));
        fs::create_dir_all(&base).unwrap();
        let mut meta = json!({
            "model": "agy/gemini-4-neon",
            "agent": "agy",
            "tier": "scout",
            "mode": "read-only",
            "agyAccount": "acct-a",
            "agyAccountSwitch": {"kind": "auto", "from": "acct-b", "to": "acct-a", "reason": "old"},
            "tierCandidates": [
                {"model": "agy/gemini-4-neon", "name": "neon", "thinking": "high"},
                {"model": "agy/claude-opus-4-6-thinking", "name": "opus", "thinking": "high"}
            ],
            "tierCandidateIndex": 0
        });
        write_json(base.join("meta.json"), &meta).unwrap();

        let escalated = escalate(&mut meta, &base, "failed", false, &[], false).unwrap();
        assert!(escalated);
        assert_eq!(meta["freshAgySession"], json!(true));
        assert!(meta.get("agyAccount").is_none());
        assert!(meta.get("agyAccountSwitch").is_none());
        let disk = json(base.join("meta.json"));
        assert_eq!(disk["freshAgySession"], json!(true));
        assert!(disk.get("agyAccount").is_none());
        assert!(disk.get("agyAccountSwitch").is_none());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn continuation_strips_preferred_and_sticky_model_missing_fields() {
        let base = std::env::temp_dir().join(format!(
            "delegate-cont-strip-model-missing-{}-{}",
            std::process::id(),
            now_ns()
        ));
        fs::create_dir_all(&base).unwrap();
        write(
            base.join("events.jsonl"),
            format!("{}\n", json!({"e":"session","id":"conv-mm-1"})),
        )
        .unwrap();
        let prompt_file = base.join("resume.md");
        write(&prompt_file, "continue\n").unwrap();
        let meta = json!({
            "model": "agy/gemini-4-neon",
            "freshAgySession": true,
            "preferredAgyAccount": "acct-b",
            "stickyModelMissing": {"from": "acct-a", "to": "acct-b", "model": "gemini-4-neon-high"}
        });
        let next = continuation_with_file(&meta, &base, &prompt_file).expect("continuation meta");
        assert!(next.get("freshAgySession").is_none());
        assert!(next.get("preferredAgyAccount").is_none());
        assert!(next.get("stickyModelMissing").is_none());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn build_model_missing_fresh_prompt_uses_parent_chain_raw_brief() {
        let base = std::env::temp_dir().join(format!(
            "delegate-mm-fresh-prompt-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let root = base.join("20261129-010000-root");
        let child = base.join("20261129-010500-child");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&child).unwrap();
        write_json(root.join("meta.json"), &json!({"run": "20261129-010000-root"})).unwrap();
        write(root.join("raw-brief.md"), "ROOT-BRIEF-W287").unwrap();
        let child_meta = json!({
            "run": "20261129-010500-child",
            "parent": "20261129-010000-root",
            "dir": child
        });
        write_json(child.join("meta.json"), &child_meta).unwrap();
        write(child.join("prompt.md"), "FOLLOWUP-REPLY-W287\n").unwrap();

        let composed = build_model_missing_fresh_prompt(&child, &child_meta);
        assert!(composed.contains("ROOT-BRIEF-W287"), "{composed}");
        assert!(composed.contains("FOLLOWUP-REPLY-W287"), "{composed}");
        assert!(composed.contains("新会话"), "{composed}");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn write_meta_preserving_caller_keeps_mid_run_adopted_caller_and_syncs_memory() {
        let base = std::env::temp_dir().join(format!(
            "delegate-sup-preserve-caller-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let run = base.join("20261130-010000-scouting-task");
        let wt = base.join("wt");
        fs::create_dir_all(&run).unwrap();
        fs::create_dir_all(&wt).unwrap();

        // Supervisor loaded stale in-memory `meta` belonging to old dead Claude session.
        let mut mem_meta = json!({
            "run": "20261130-010000-scouting-task",
            "phase": "scouting",
            "caller": "old-dead-claude",
            "callerSource": "CLAUDE_CODE_SESSION_ID",
            "workdir": wt.join("missing-subdir"),
            "worktree": { "path": wt },
        });
        write_json(run.join("meta.json"), &mem_meta).unwrap();

        // While supervisor is running, `delegate adopt` updates `caller` & `callerSource` on disk.
        let mut adopted_disk = json(run.join("meta.json"));
        adopted_disk["caller"] = json!("new-agy-conv-1");
        adopted_disk["callerSource"] = json!("ANTIGRAVITY_CONVERSATION_ID");
        write_json(run.join("meta.json"), &adopted_disk).unwrap();

        // Supervisor transitions phase and persists meta using helper.
        mem_meta["phase"] = json!("preparing");
        write_meta_preserving_caller(&run, &mut mem_meta).unwrap();

        // Both on-disk meta.json and in-memory `mem_meta` keep the adopted caller AND new phase!
        let disk_after = json(run.join("meta.json"));
        assert_eq!(s(&disk_after, "caller"), "new-agy-conv-1");
        assert_eq!(s(&disk_after, "callerSource"), "ANTIGRAVITY_CONVERSATION_ID");
        assert_eq!(s(&disk_after, "phase"), "preparing");
        assert_eq!(s(&mem_meta, "caller"), "new-agy-conv-1");
        assert_eq!(s(&mem_meta, "callerSource"), "ANTIGRAVITY_CONVERSATION_ID");

        // Subsequent supervisor helper (`ensure_worktree_workdir_exists`) also preserves a second adopt.
        let mut adopted_disk2 = json(run.join("meta.json"));
        adopted_disk2["caller"] = json!("new-agy-conv-2");
        adopted_disk2["callerSource"] = json!("DELEGATE_CALLER");
        write_json(run.join("meta.json"), &adopted_disk2).unwrap();

        ensure_worktree_workdir_exists(&run, &mut mem_meta).unwrap();
        let disk_after2 = json(run.join("meta.json"));
        assert_eq!(s(&disk_after2, "caller"), "new-agy-conv-2");
        assert_eq!(s(&disk_after2, "callerSource"), "DELEGATE_CALLER");
        assert_eq!(s(&disk_after2, "workdir"), wt.to_string_lossy());
        assert_eq!(s(&mem_meta, "caller"), "new-agy-conv-2");

        // Same caller with updated callerSource on disk is preserved too.
        let mut disk_src_change = json(run.join("meta.json"));
        disk_src_change["callerSource"] = json!("ANTIGRAVITY_CONVERSATION_ID");
        write_json(run.join("meta.json"), &disk_src_change).unwrap();
        mem_meta["phase"] = json!("running");
        write_meta_preserving_caller(&run, &mut mem_meta).unwrap();
        assert_eq!(
            s(&json(run.join("meta.json")), "callerSource"),
            "ANTIGRAVITY_CONVERSATION_ID"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn settle_shared_map_wait_adopts_without_consuming_scout_and_fails_closed_on_error() {
        let base = std::env::temp_dir().join(format!(
            "delegate-shared-map-wait-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let repo = base.join("repo");
        fs::create_dir_all(&repo).unwrap();

        // Case 1: shared scout succeeds -> writer adopts map, does NOT consume scout, classified as reused-map.
        let scout_ok = base.join("20261130-130000-scout-shared");
        let writer_ok = base.join("20261130-130005-writer-1");
        fs::create_dir_all(&scout_ok).unwrap();
        fs::create_dir_all(&writer_ok).unwrap();
        write_json(
            scout_ok.join("meta.json"),
            &json!({
                "run": "20261130-130000-scout-shared",
                "mode": "read-only",
                "tier": "scout",
                "workdir": repo,
                "base": {"head": "abc1234567890"},
            }),
        )
        .unwrap();
        write(scout_ok.join("result.md"), "请改 `src/lib.rs` 第 10 行。\n").unwrap();
        write(scout_ok.join("exit_code"), "0\n").unwrap();
        write_json(scout_ok.join("summary.json"), &json!({"state": "answered"})).unwrap();

        let mut w_meta = json!({
            "run": "20261130-130005-writer-1",
            "mode": "write",
            "tier": "write",
            "workdir": repo,
            "mapSource": "20261130-130000-scout-shared",
            "scoutRun": "20261130-130000-scout-shared",
            "scoutRunDir": scout_ok,
            "scout": {
                "run": "20261130-130000-scout-shared",
                "status": "waiting",
                "reused": true,
                "mapSource": "20261130-130000-scout-shared",
                "mapSourceKind": "run",
            },
        });
        write_json(writer_ok.join("meta.json"), &w_meta).unwrap();
        touch(writer_ok.join(".scouting"));

        let note = settle_shared_map_wait(
            &writer_ok,
            &mut w_meta,
            &scout_ok,
            "20261130-130000-scout-shared",
            &repo,
            epoch(),
        )
        .unwrap()
        .expect("expected adopted note");
        assert!(note.contains("src/lib.rs"), "{note}");
        assert!(read(writer_ok.join("scout-map.md")).contains("src/lib.rs"));
        assert_eq!(s(&w_meta, "mapSource"), "20261130-130000-scout-shared");
        assert_eq!(s(&w_meta, "mapBaseCommit"), "abc1234567890");
        assert_eq!(s(&w_meta["scout"], "status"), "accepted");
        assert!(b(&w_meta["scout"], "reused"));
        // Shared scout must NOT be marked consumed or delivered.
        assert!(!scout_ok.join(".delivered").exists());
        let scout_meta_after = json(scout_ok.join("meta.json"));
        assert!(s(&scout_meta_after, "repliedAt").is_empty());
        assert!(s(&scout_meta_after, "scoutAdoptedBy").is_empty());

        // Verify `usage --by scout` sees this writer as `reused-map`.
        write_json(writer_ok.join("meta.json"), &w_meta).unwrap();
        let mut w_sum = json!({"state": "delivered"});
        apply_scout_summary(&w_meta, &mut w_sum);
        write_json(writer_ok.join("summary.json"), &w_sum).unwrap();
        assert_eq!(s(&w_sum, "mapSource"), "20261130-130000-scout-shared");
        assert!(b(&w_sum["scout"], "reused"));

        // Case 2: shared scout fails / stops / policyRefused / empty -> fail-closed per P7.
        for (tag, scout_state, result_body, sum_doc, expected_err) in [
            ("failed", "failed", "", json!({"state": "failed"}), "未正常完成（状态：failed）"),
            ("stopped", "stopped", "", json!({"state": "stopped"}), "未正常完成（状态：stopped）"),
            ("empty", "answered", "   \n", json!({"state": "answered"}), "result.md 为空"),
            (
                "policy",
                "answered",
                "some text",
                json!({"state": "answered", "policyRefused": true}),
                "内容策略拦截",
            ),
        ] {
            let s_dir = base.join(format!("scout-{tag}"));
            let w_dir = base.join(format!("writer-{tag}"));
            fs::create_dir_all(&s_dir).unwrap();
            fs::create_dir_all(&w_dir).unwrap();
            let sid = format!("20261130-130100-scout-{tag}");
            write_json(
                s_dir.join("meta.json"),
                &json!({"run": sid, "mode": "read-only", "tier": "scout"}),
            )
            .unwrap();
            if !result_body.is_empty() {
                write(s_dir.join("result.md"), result_body).unwrap();
            }
            write(s_dir.join("exit_code"), if scout_state == "answered" { "0\n" } else { "1\n" })
                .unwrap();
            write_json(s_dir.join("summary.json"), &sum_doc).unwrap();

            let mut wm = json!({
                "run": format!("20261130-130105-writer-{tag}"),
                "mode": "write",
                "tier": "write",
                "workdir": repo,
                "mapSource": sid,
                "scoutRun": sid,
                "scoutRunDir": s_dir,
            });
            write_json(w_dir.join("meta.json"), &wm).unwrap();
            touch(w_dir.join(".scouting"));

            let res = settle_shared_map_wait(&w_dir, &mut wm, &s_dir, &sid, &repo, epoch()).unwrap();
            assert!(res.is_none(), "case {tag} must fail-closed");
            assert!(!w_dir.join(".scouting").exists(), "case {tag} must remove .scouting");
            assert_eq!(read(w_dir.join("exit_code")).trim(), "1");
            let wsum = json(w_dir.join("summary.json"));
            assert_eq!(s(&wsum, "state"), "failed");
            assert!(
                s(&wsum, "error").contains(expected_err),
                "case {tag} unexpected error: {}",
                s(&wsum, "error")
            );
            assert!(!s_dir.join(".delivered").exists(), "case {tag} must not touch shared scout");
        }

        let _ = fs::remove_dir_all(&base);
    }

    fn seed_test_agy_account(config_root: &Path, state_root: &Path) {
        let acct_root = config_root.join("agy-accounts");
        let slot_dir = acct_root.join("acct-a");
        fs::create_dir_all(&slot_dir).unwrap();
        write_json(
            acct_root.join("accounts.json"),
            &json!({
                "version": 1,
                "active": "acct-a",
                "mode": "fixed",
                "accounts": {
                    "acct-a": {
                        "email": "test@example.com",
                        "addedAt": "2026-12-01T00:00:00Z",
                        "loginGen": 1
                    }
                }
            }),
        )
        .unwrap();
        write(
            slot_dir.join("oauth_creds.json"),
            r#"{"access_token":"tok","refresh_token":"ref","expiry_date":4102444800000}"#,
        )
        .unwrap();
        write_json(
            state_root.join("agy-quota.json"),
            &json!({
                "version": 1,
                "accounts": {
                    "acct-a": {
                        "modelCatalog": [
                            {"id": "gemini-4-neon-high", "name": "Gemini 4 Neon (High)"}
                        ],
                        "modelCatalogUpdatedEpoch": epoch() as i64
                    }
                }
            }),
        )
        .unwrap();
    }

    fn write_exec_script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn agy_404_auto_retry_recovers_once_preserves_worktree_and_records_trace() {
        let base = std::env::temp_dir().join(format!(
            "delegate-agy-404-recover-once-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let state_root = base.join("state");
        let config_root = base.join("config");
        let run = base.join("run");
        let wt = base.join("wt");
        fs::create_dir_all(&state_root).unwrap();
        fs::create_dir_all(&config_root).unwrap();
        fs::create_dir_all(&run).unwrap();
        fs::create_dir_all(&wt).unwrap();
        let _state_guard = crate::common::override_test_state_dir(state_root.clone());
        let _config_guard = crate::common::override_test_config_dir(config_root.clone());
        seed_test_agy_account(&config_root, &state_root);

        // Pre-existing uncommitted edit in worktree must survive intact across 404 auto-retry.
        write(wt.join("wip.txt"), "keep-me-uncommitted\n").unwrap();
        write(run.join("prompt.md"), "ORIGINAL_TASK_CONTEXT_404\n").unwrap();

        let count_file = base.join("calls.txt");
        let args_log = base.join("args.log");
        let stdin_log = base.join("stdin.log");
        let mock_bin = base.join("mock-agy.sh");
        write_exec_script(
            &mock_bin,
            &format!(
                "#!/bin/sh\n\
                 n=0\n\
                 [ -f '{cnt}' ] && n=$(cat '{cnt}')\n\
                 n=$((n + 1))\n\
                 printf '%s' \"$n\" > '{cnt}'\n\
                 printf 'CALL=%s ARGS=%s\\n' \"$n\" \"$*\" >> '{alog}'\n\
                 IFS= read -r first_line || true\n\
                 printf 'CALL=%s STDIN=%s\\n' \"$n\" \"$first_line\" >> '{slog}'\n\
                 if [ \"$n\" -eq 1 ]; then\n\
                   printf '%s\\n' '{{\"event\":\"init\",\"conversation_id\":\"conv-404-old\"}}'\n\
                   printf '%s\\n' '{{\"event\":\"result\",\"result\":{{\"conversation_id\":\"conv-404-old\",\"status\":\"ERROR\",\"error\":\"AGY_ERROR: {{\\\"short_error\\\":\\\"NOT_FOUND (code 404): Requested entity was not found.\\\",\\\"status\\\":\\\"NOT_FOUND\\\",\\\"error_code\\\":404,\\\"code_kind\\\":\\\"http\\\",\\\"retryable\\\":false}}\",\"response\":\"\"}}}}'\n\
                   exit 1\n\
                 fi\n\
                 printf '%s\\n' '{{\"event\":\"init\",\"conversation_id\":\"conv-404-fresh\"}}'\n\
                 printf '%s\\n' '{{\"event\":\"result\",\"result\":{{\"conversation_id\":\"conv-404-fresh\",\"status\":\"SUCCESS\",\"response\":\"Recovered cleanly after 404.\\n\",\"usage\":{{\"input_tokens\":10,\"output_tokens\":5}}}}}}'\n\
                 exit 0\n",
                cnt = count_file.display(),
                alog = args_log.display(),
                slog = stdin_log.display(),
            ),
        );

        let mut meta = json!({
            "run": "20261202-030000-agy-404-once",
            "dir": run,
            "repo": wt,
            "workdir": wt,
            "mode": "write",
            "agent": "agy",
            "model": "agy/gemini-4-neon",
            "thinking": "high",
            "fork": "conv-404-parent",
            "agentBin": mock_bin,
            "noAppend": true,
            "agyAccountSwitch": {"kind": "auto", "from": "acct-b", "to": "acct-a", "reason": "initial auto"},
            "timeoutSeconds": 30,
        });
        write_json(run.join("meta.json"), &meta).unwrap();

        let holder = Arc::new(AtomicI32::new(0));
        let grace = Arc::new(Mutex::new(None));
        let first = attempts_from(&meta, &run, 1, holder.clone(), grace.clone());
        assert_eq!(first.0, "failed");
        assert_eq!(first.2, 1);

        let (v, ans, att) =
            try_agy_404_auto_retry(&mut meta, &run, first, None, holder, grace);
        assert_eq!(
            v,
            "ok",
            "first 404 should auto-recover once; stderr={} events={}",
            read(run.join("stderr.log")),
            read(run.join("events.jsonl"))
        );
        assert!(ans.contains("Recovered cleanly after 404"), "{ans}");
        assert_eq!(att, 2);
        assert_eq!(read(&count_file).trim(), "2");

        // Uncommitted worktree file must be untouched.
        assert_eq!(read(wt.join("wip.txt")), "keep-me-uncommitted\n");

        // Call 1 must have carried `--conversation conv-404-parent`; Call 2 (404 auto-retry)
        // must open a fresh session without `--conversation` or any old session id, and carry
        // original task context followed by the 404 continuation hint.
        let args_txt = read(&args_log);
        let call1_args = args_txt
            .lines()
            .find(|l| l.starts_with("CALL=1 "))
            .expect("call 1 args");
        assert!(
            call1_args.contains("--conversation conv-404-parent"),
            "initial sticky call must pass --conversation: {call1_args}"
        );
        let call2_args = args_txt
            .lines()
            .find(|l| l.starts_with("CALL=2 "))
            .expect("call 2 args");
        assert!(
            !call2_args.contains("--conversation"),
            "404 retry must open fresh session without --conversation: {call2_args}"
        );
        assert!(
            !call2_args.contains("conv-404-parent") && !call2_args.contains("conv-404-old"),
            "404 retry must not reuse old session id: {call2_args}"
        );
        let retry_prompt = read(run.join("agy-404-retry-prompt.md"));
        let orig_pos = retry_prompt
            .find("ORIGINAL_TASK_CONTEXT_404")
            .expect("original task in retry prompt");
        let hint_pos = retry_prompt
            .find("git status")
            .expect("git status hint in retry prompt");
        assert!(orig_pos < hint_pos, "404 continuation hint must follow original task context");
        assert!(retry_prompt.contains("git diff"), "{retry_prompt}");
        assert!(retry_prompt.contains("404"), "{retry_prompt}");

        // Meta persistence & preserved prior switch.
        assert!(b(&meta, "agy404AutoRecovered"));
        let disk_meta = json(run.join("meta.json"));
        assert!(b(&disk_meta, "agy404AutoRecovered"));
        assert_eq!(disk_meta["agy404AutoRecovery"]["attempt"], json!(1));
        assert_eq!(disk_meta["agy404AutoRecovery"]["nextAttempt"], json!(2));
        assert_eq!(s(&disk_meta["agyAccountSwitch"], "kind"), "auto");

        // Diagnostic event logged in run/events.jsonl and global state/events.jsonl.
        let run_evs = crate::runs::events(&run);
        let retry_ev = run_evs
            .iter()
            .find(|e| s(e, "e") == "agy_404_auto_retry")
            .expect("agy_404_auto_retry in run events.jsonl");
        assert_eq!(retry_ev["attempt"], json!(1));
        assert_eq!(retry_ev["nextAttempt"], json!(2));
        let global_evs = read(state_root.join("events.jsonl"));
        assert!(global_evs.contains("agy_404_auto_retry"), "{global_evs}");

        // Status exposes the recovery trace.
        let st = crate::runs::status(&run);
        assert!(b(&st, "agy404AutoRecovered"));
        assert_eq!(st["agy404AutoRecovery"]["nextAttempt"], json!(2));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn agy_404_auto_retry_stops_after_second_404_without_looping() {
        let base = std::env::temp_dir().join(format!(
            "delegate-agy-404-second-fail-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let state_root = base.join("state");
        let config_root = base.join("config");
        let run = base.join("run");
        let wt = base.join("wt");
        fs::create_dir_all(&state_root).unwrap();
        fs::create_dir_all(&config_root).unwrap();
        fs::create_dir_all(&run).unwrap();
        fs::create_dir_all(&wt).unwrap();
        let _state_guard = crate::common::override_test_state_dir(state_root.clone());
        let _config_guard = crate::common::override_test_config_dir(config_root.clone());
        seed_test_agy_account(&config_root, &state_root);

        write(run.join("prompt.md"), "TASK_ALWAYS_404\n").unwrap();
        let count_file = base.join("calls.txt");
        let mock_bin = base.join("mock-agy-always-404.sh");
        write_exec_script(
            &mock_bin,
            &format!(
                "#!/bin/sh\n\
                 n=0\n\
                 [ -f '{cnt}' ] && n=$(cat '{cnt}')\n\
                 n=$((n + 1))\n\
                 printf '%s' \"$n\" > '{cnt}'\n\
                 printf '%s\\n' '{{\"event\":\"init\",\"conversation_id\":\"conv-404-'\"$n\"'\"}}'\n\
                 printf '%s\\n' '{{\"event\":\"result\",\"result\":{{\"conversation_id\":\"conv-404-'\"$n\"'\",\"status\":\"ERROR\",\"error\":\"AGY_ERROR: {{\\\"short_error\\\":\\\"NOT_FOUND (code 404): Requested entity was not found.\\\",\\\"status\\\":\\\"NOT_FOUND\\\",\\\"error_code\\\":404,\\\"code_kind\\\":\\\"http\\\",\\\"retryable\\\":false}}\",\"response\":\"\"}}}}'\n\
                 exit 1\n",
                cnt = count_file.display(),
            ),
        );

        let mut meta = json!({
            "run": "20261202-030100-agy-404-twice",
            "dir": run,
            "repo": wt,
            "workdir": wt,
            "mode": "write",
            "agent": "agy",
            "model": "agy/gemini-4-neon",
            "thinking": "high",
            "agentBin": mock_bin,
            "noAppend": true,
            "timeoutSeconds": 30,
        });
        write_json(run.join("meta.json"), &meta).unwrap();

        let holder = Arc::new(AtomicI32::new(0));
        let grace = Arc::new(Mutex::new(None));
        let first = attempts_from(&meta, &run, 1, holder.clone(), grace.clone());
        assert_eq!(first.0, "failed");

        let (v, _ans, att) =
            try_agy_404_auto_retry(&mut meta, &run, first, None, holder.clone(), grace.clone());
        assert_eq!(v, "failed", "second 404 must fail directly");
        assert_eq!(att, 2);
        assert_eq!(read(&count_file).trim(), "2", "must execute at most 1 auto-retry");
        assert!(b(&meta, "agy404AutoRecovered"));

        // Even if called again later in the same run lifecycle (e.g. rework round), 0 extra retries.
        let (v2, _ans2, att2) =
            try_agy_404_auto_retry(&mut meta, &run, (v, String::new(), att), None, holder, grace);
        assert_eq!(v2, "failed");
        assert_eq!(att2, 2);
        assert_eq!(read(&count_file).trim(), "2");

        let retry_events = crate::runs::events(&run)
            .into_iter()
            .filter(|e| s(e, "e") == "agy_404_auto_retry")
            .count();
        assert_eq!(retry_events, 1);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn agy_404_auto_retry_never_triggers_on_401_403_429_non_404_timeout_or_non_agy() {
        let base = std::env::temp_dir().join(format!(
            "delegate-agy-404-exclusions-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let state_root = base.join("state");
        let config_root = base.join("config");
        fs::create_dir_all(&state_root).unwrap();
        fs::create_dir_all(&config_root).unwrap();
        let _state_guard = crate::common::override_test_state_dir(state_root.clone());
        let _config_guard = crate::common::override_test_config_dir(config_root.clone());
        seed_test_agy_account(&config_root, &state_root);

        let cases = [
            (
                "401-auth",
                "agy",
                "agy/gemini-4-neon",
                "failed",
                false,
                r#"AGY_ERROR: {"short_error":"UNAUTHENTICATED (code 401): Expected OAuth 2 access token","status":"UNAUTHENTICATED","error_code":401}"#,
            ),
            (
                "403-forbidden",
                "agy",
                "agy/gemini-4-neon",
                "failed",
                false,
                r#"AGY_ERROR: {"short_error":"PERMISSION_DENIED (code 403): Forbidden","status":"PERMISSION_DENIED","error_code":403}"#,
            ),
            (
                "429-quota",
                "agy",
                "agy/gemini-4-neon",
                "failed",
                false,
                r#"AGY_ERROR: {"short_error":"RESOURCE_EXHAUSTED (code 429): Individual quota reached.","status":"RESOURCE_EXHAUSTED","error_code":429}"#,
            ),
            (
                "generic-404-text",
                "agy",
                "agy/gemini-4-neon",
                "failed",
                false,
                "HTTP 404 Not Found: endpoint missing",
            ),
            (
                "model-not-found",
                "agy",
                "agy/gemini-4-neon",
                "failed",
                false,
                r#"AGY_ERROR: {"short_error":"NOT_FOUND (code 404): Model not found","status":"NOT_FOUND","error_code":404}"#,
            ),
            (
                "timeout-verdict",
                "agy",
                "agy/gemini-4-neon",
                "timeout",
                false,
                r#"AGY_ERROR: {"short_error":"NOT_FOUND (code 404): Requested entity was not found.","status":"NOT_FOUND","error_code":404}"#,
            ),
            (
                "non-agy-pi",
                "pi",
                "openai/gpt-5",
                "failed",
                false,
                r#"AGY_ERROR: {"short_error":"NOT_FOUND (code 404): Requested entity was not found.","status":"NOT_FOUND","error_code":404}"#,
            ),
            (
                "reviewer",
                "agy",
                "agy/gemini-4-neon",
                "failed",
                true,
                r#"AGY_ERROR: {"short_error":"NOT_FOUND (code 404): Requested entity was not found.","status":"NOT_FOUND","error_code":404}"#,
            ),
        ];

        for (tag, agent, model, verdict, is_reviewer, err_detail) in cases {
            let run = base.join(format!("run-{tag}"));
            let wt = base.join(format!("wt-{tag}"));
            fs::create_dir_all(&run).unwrap();
            fs::create_dir_all(&wt).unwrap();
            write(run.join("prompt.md"), "DO_NOT_RETRY\n").unwrap();
            write(
                run.join("events.jsonl"),
                format!(
                    "{}\n",
                    json!({"e": "turn_error", "attempt": 1, "detail": err_detail})
                ),
            )
            .unwrap();

            let count_file = base.join(format!("calls-{tag}.txt"));
            let mock_bin = base.join(format!("mock-{tag}.sh"));
            write_exec_script(
                &mock_bin,
                &format!(
                    "#!/bin/sh\necho 1 > '{}'\nexit 0\n",
                    count_file.display()
                ),
            );

            let mut meta = json!({
                "run": format!("20261202-030200-{tag}"),
                "dir": run,
                "repo": wt,
                "workdir": wt,
                "mode": "write",
                "agent": agent,
                "model": model,
                "agentBin": mock_bin,
                "isReviewer": is_reviewer,
                "noAppend": true,
            });
            write_json(run.join("meta.json"), &meta).unwrap();

            let holder = Arc::new(AtomicI32::new(0));
            let grace = Arc::new(Mutex::new(None));
            let (v, _a, att) = try_agy_404_auto_retry(
                &mut meta,
                &run,
                (verdict.into(), String::new(), 1),
                None,
                holder,
                grace,
            );
            assert_eq!(v, verdict, "case {tag} must keep original verdict");
            assert_eq!(att, 1, "case {tag} must not increment attempts");
            assert!(!count_file.exists(), "case {tag} must never invoke mock_bin");
            assert!(!b(&meta, "agy404AutoRecovered"), "case {tag} must not set agy404AutoRecovered");
            assert!(
                !crate::runs::events(&run)
                    .iter()
                    .any(|e| s(e, "e") == "agy_404_auto_retry"),
                "case {tag} must not emit agy_404_auto_retry"
            );
        }

        let _ = fs::remove_dir_all(&base);
    }
}
