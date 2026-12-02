use super::*;

pub(super) fn temp_home_has_core_token(temp_home: &Path) -> bool {
    CRED_FILES.iter().any(|cf| {
        cf.is_core_token
            && fs::metadata(temp_home.join(cf.home_rel))
                .is_ok_and(|m| m.is_file() && m.len() > 0)
    })
}

pub(super) struct OAuthSlotCapture {
    pub(super) id: String,
    pub(super) email: String,
    pub(super) label: String,
    pub(super) files: Vec<&'static str>,
    pub(super) active_after: Value,
}

#[allow(clippy::too_many_arguments)]
fn run_isolated_agy_oauth_to_slot(
    agy_bin: &Path,
    real_home: &Path,
    root: &Path,
    explicit_id: Option<&str>,
    label_opt: Option<&str>,
    overwrite: bool,
    login_args: &[String],
    json_out: bool,
    cmd_label: &str,
) -> Res<OAuthSlotCapture> {
    if let Some(id) = explicit_id {
        let state = load_state(root);
        if state["accounts"].get(id).is_some() && !overwrite {
            return Err(format!(
                "account slot {id:?} already exists (pass --overwrite to replace)"
            ));
        }
    }

    let temp_home = TempHome::create()?;
    for marker in KEYRING_MARKERS {
        let src = real_home.join(marker);
        if src.is_file() {
            let dst = temp_home.path.join(marker);
            if let Some(parent) = dst.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = fs::copy(&src, &dst);
        }
    }

    if !json_out {
        eprintln!(
            "{cmd_label}: launching {} in isolated temporary HOME.",
            agy_bin.display()
        );
        eprintln!("Complete agy sign-in, then exit agy to save credentials into the slot.");
    }

    let mut cmd = Command::new(agy_bin);
    crate::common::strip_antigravity_env(&mut cmd);
    cmd.args(login_args)
        .env("HOME", &temp_home.path)
        .env("XDG_CONFIG_HOME", temp_home.path.join(".config"))
        .env("XDG_CACHE_HOME", temp_home.path.join(".cache"))
        .env("XDG_STATE_HOME", temp_home.path.join(".local/state"))
        .env("AGY_SWAP_SKIP_SYNC", "1")
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    preserve_real_toolchain_envs(&mut cmd, real_home);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to run {}: {e}", agy_bin.display()))?;
    let mut prompted_logged_in = false;
    let status = loop {
        if let Some(st) = child
            .try_wait()
            .map_err(|e| format!("failed while waiting for {}: {e}", agy_bin.display()))?
        {
            break st;
        }
        if !json_out && !prompted_logged_in && temp_home_has_core_token(&temp_home.path) {
            prompted_logged_in = true;
            let mut err = std::io::stderr().lock();
            if err.is_terminal() {
                let _ = write!(
                    err,
                    "\r\n\x1b[1;32m>>> 已登录，按两次 Ctrl+D 退出 agy 即保存 <<<\x1b[0m\r\n"
                );
            } else {
                let _ = writeln!(err, ">>> 已登录，按两次 Ctrl+D 退出 agy 即保存 <<<");
            }
            let _ = err.flush();
        }
        thread::sleep(Duration::from_millis(200));
    };

    let has_core = temp_home_has_core_token(&temp_home.path);
    if !has_core {
        return Err(format!(
            "agy exited ({}) without writing OAuth credential files in temporary HOME; no account saved",
            status
        ));
    }

    let captured_email = live_email(&temp_home.path).unwrap_or_default();

    let _lock = acquire_accounts_lock(root)?;
    let mut state = load_state(root);
    let existing_map = state["accounts"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    let id = match explicit_id {
        Some(id) => {
            if existing_map.contains_key(id) && !overwrite {
                return Err(format!(
                    "account slot {id:?} already exists (pass --overwrite to replace)"
                ));
            }
            id.to_string()
        }
        None => derive_id(&captured_email, &existing_map),
    };
    validate_id(&id)?;

    let prev_gen = slot_login_gen(&state, &id);
    let next_gen = prev_gen.saturating_add(1);
    let preserved_label = state["accounts"][&id]["label"]
        .as_str()
        .unwrap_or("")
        .to_string();
    let label = label_opt
        .map(str::to_string)
        .unwrap_or(preserved_label);
    let preserved_last_used = state["accounts"][&id]["lastUsedAt"]
        .as_str()
        .unwrap_or("")
        .to_string();

    let dst_slot = slot_dir(root, &id);
    if overwrite && dst_slot.exists() {
        let _ = fs::remove_dir_all(&dst_slot);
    }
    let copied = save_live_to_slot(&temp_home.path, &dst_slot)?;
    if copied == 0 || !slot_has_core_token(&dst_slot) {
        let _ = fs::remove_dir_all(&dst_slot);
        return Err("no valid agy credential files were captured".into());
    }

    let now = iso();
    if !state["accounts"].is_object() {
        state["accounts"] = json!({});
    }
    state["schemaVersion"] = json!(SCHEMA_VERSION);
    state["accounts"][&id] = json!({
        "id": id,
        "email": captured_email,
        "label": label,
        "addedAt": now,
        "lastUsedAt": preserved_last_used,
        "lastSyncedAt": now,
        "loginGen": next_gen,
        "source": "login",
    });
    save_state(root, &state)?;

    let files = slot_present_files(&dst_slot);
    Ok(OAuthSlotCapture {
        id,
        email: captured_email,
        label,
        files,
        active_after: state["active"].clone(),
    })
}

fn split_passthrough_args(args: &[String]) -> (Vec<String>, Vec<String>) {
    let mut main_args = Vec::new();
    let mut passthrough_args = Vec::new();
    let mut seen_sep = false;
    for a in args {
        if !seen_sep && a == "--" {
            seen_sep = true;
            continue;
        }
        if seen_sep {
            passthrough_args.push(a.clone());
        } else {
            main_args.push(a.clone());
        }
    }
    (main_args, passthrough_args)
}

pub(super) fn cmd_add(args: &[String]) -> Res<i32> {
    let (main_args, passthrough_args) = split_passthrough_args(args);
    let (pos, flags, kv) = parse_simple(
        "delegate agy account add [<id>] [--label TEXT] [--overwrite] [--agy-bin PATH] [--json]",
        &main_args,
        &["--overwrite", "--json"],
        &["--id", "--label", "--agy-bin", "--login-arg"],
    )?;
    if pos.len() > 1 {
        return Err("add accepts at most one positional <id>".into());
    }
    let explicit_id = value(&kv, "--id")
        .or_else(|| pos.first().map(String::as_str))
        .map(str::to_string);
    if let Some(ref id) = explicit_id {
        if id.eq_ignore_ascii_case(AUTO_ACCOUNT_ID) {
            return Err("account slot id \"auto\" is reserved for automatic selection mode".into());
        }
        validate_id(id)?;
    }
    let label_opt = value(&kv, "--label");
    let overwrite = has(&flags, "--overwrite");
    let json_out = has(&flags, "--json");
    let agy_bin = resolve_agy_bin(value(&kv, "--agy-bin"))?;

    let mut login_args: Vec<String> = kv
        .iter()
        .filter(|(k, _)| k == "--login-arg")
        .map(|(_, v)| v.clone())
        .collect();
    login_args.extend(passthrough_args);

    let real_home = home();
    let root = accounts_root();
    let cap = run_isolated_agy_oauth_to_slot(
        &agy_bin,
        &real_home,
        &root,
        explicit_id.as_deref(),
        label_opt,
        overwrite,
        &login_args,
        json_out,
        "delegate agy account add",
    )?;
    let _ = clear_slot_auth_failed_in(&state_dir(), &cap.id);

    if json_out {
        println!(
            "{}",
            json!({
                "ok": true,
                "id": cap.id,
                "email": cap.email,
                "label": cap.label,
                "files": cap.files,
                "fileCount": cap.files.len(),
                "active": cap.active_after,
            })
        );
    } else {
        println!(
            "saved agy account slot {} ({}, {} files); active account unchanged ({}).",
            cap.id,
            if cap.email.is_empty() {
                "email unknown"
            } else {
                &cap.email
            },
            cap.files.len(),
            cap.active_after.as_str().unwrap_or("none")
        );
        println!("其他机器跑 lan-agent-sync 同步新槽位。");
        println!("Next: delegate agy account use {} | delegate agy login {}", cap.id, cap.id);
    }
    Ok(0)
}

pub(super) struct HostLoginInstallResult {
    pub(super) saved_back_id: Option<String>,
    pub(super) saved_back_files: usize,
    pub(super) installed: usize,
}

pub(super) fn save_back_and_install_host_login(
    root: &Path,
    home_dir: &Path,
    state: &mut Value,
    target_id: &str,
    did_oauth: bool,
) -> Res<HostLoginInstallResult> {
    let target_slot = slot_dir(root, target_id);
    let current_live_email = live_email(home_dir).unwrap_or_default();
    let save_back_owner = find_slot_by_email(state, &current_live_email);

    let now = iso();
    let mut saved_back_files = 0usize;
    let mut saved_back_id: Option<String> = None;
    if let Some(owner_id) = save_back_owner {
        // Do not clobber a slot we just freshly re-authenticated via OAuth with stale live creds.
        if !(did_oauth && owner_id == target_id) {
            let owner_slot = slot_dir(root, &owner_id);
            let owner_email = s(&state["accounts"][&owner_id], "email").to_string();
            saved_back_files = save_live_to_slot_checked(home_dir, &owner_slot, &owner_email)?;
            if saved_back_files > 0 {
                let next_gen = slot_login_gen(state, &owner_id).saturating_add(1);
                if let Some(obj) = state["accounts"][&owner_id].as_object_mut() {
                    obj.insert("lastSyncedAt".into(), json!(now));
                    obj.insert("loginGen".into(), json!(next_gen));
                    if obj.get("email").and_then(Value::as_str).unwrap_or("").is_empty()
                        && !current_live_email.is_empty()
                    {
                        obj.insert("email".into(), json!(current_live_email));
                    }
                }
                save_state(root, state)?;
            }
            saved_back_id = Some(owner_id);
        }
    }

    let installed = install_slot_to_home(&target_slot, home_dir)?;
    let _ = clear_pending_host_login(root);
    Ok(HostLoginInstallResult {
        saved_back_id,
        saved_back_files,
        installed,
    })
}

pub(super) enum DeferHostLoginOutcome {
    UntrackedLive {
        message: String,
        live_email: String,
    },
    AlreadyCurrentHost {
        cleared_pending: bool,
    },
    Deferred {
        previous_host: String,
        current_host_display: String,
    },
}

pub(super) fn defer_host_login_in(
    root: &Path,
    home_dir: &Path,
    target_id: &str,
) -> Res<DeferHostLoginOutcome> {
    let target_slot = slot_dir(root, target_id);
    let _lock = acquire_accounts_lock(root)?;
    let state = load_state(root);
    if state["accounts"].get(target_id).is_none() || !slot_has_core_token(&target_slot) {
        return Err(format!(
            "account slot {target_id:?} is unavailable or missing core OAuth credential files"
        ));
    }

    let current_live_email = live_email(home_dir).unwrap_or_default();
    let live_slot_id = find_slot_by_email(&state, &current_live_email);

    if live_slot_id.is_none() && home_has_any_live_creds(home_dir) {
        let msg = if current_live_email.is_empty() {
            "live ~/.gemini credentials exist but do not match any saved slot; import/save them first or pass --force".to_string()
        } else {
            format!(
                "live ~/.gemini account ({}) is not tracked in any saved slot; import/save it first or pass --force",
                mask_email(&current_live_email)
            )
        };
        return Ok(DeferHostLoginOutcome::UntrackedLive {
            message: msg,
            live_email: current_live_email,
        });
    }

    if live_slot_id.as_deref() == Some(target_id) {
        let cleared_pending = clear_pending_host_login(root)?;
        return Ok(DeferHostLoginOutcome::AlreadyCurrentHost { cleared_pending });
    }

    let previous_host = live_slot_id.clone().unwrap_or_default();
    let current_host_display = if !previous_host.is_empty() {
        previous_host.clone()
    } else if !current_live_email.is_empty() {
        mask_email(&current_live_email)
    } else {
        "无".to_string()
    };
    save_pending_host_login(root, target_id, &previous_host)?;
    Ok(DeferHostLoginOutcome::Deferred {
        previous_host,
        current_host_display,
    })
}

pub(super) enum ApplyPendingOutcome {
    NoPending,
    KeptDueToBareAgy {
        target: String,
        bare: Vec<RunningAgy>,
    },
    AlreadyLive {
        target: String,
    },
    ClearedWarning {
        target: String,
        reason: &'static str,
        message: String,
    },
    Applied {
        target: String,
        install: HostLoginInstallResult,
    },
}

pub(super) fn apply_pending_host_login_in_with<F>(
    root: &Path,
    home_dir: &Path,
    quota_cache: &Value,
    detect_bare: F,
) -> Res<ApplyPendingOutcome>
where
    F: FnOnce() -> Vec<RunningAgy>,
{
    let pending_path = pending_host_login_path(root);
    if !pending_path.exists() {
        return Ok(ApplyPendingOutcome::NoPending);
    }

    let _lock = acquire_accounts_lock(root)?;
    if !pending_path.exists() {
        return Ok(ApplyPendingOutcome::NoPending);
    }

    let Some(pending) = load_pending_host_login(root) else {
        let _ = clear_pending_host_login(root);
        return Ok(ApplyPendingOutcome::ClearedWarning {
            target: String::new(),
            reason: "invalid_pending_file",
            message: "[delegate] 警告：待切换主控预约文件格式无效，已清理并继续启动 agy。"
                .to_string(),
        });
    };

    let bare = detect_bare();
    if !bare.is_empty() {
        return Ok(ApplyPendingOutcome::KeptDueToBareAgy {
            target: pending.target,
            bare,
        });
    }

    let mut state = load_state(root);
    let current_live_email = live_email(home_dir).unwrap_or_default();
    let live_slot_id = find_slot_by_email(&state, &current_live_email);
    if live_slot_id.as_deref() == Some(pending.target.as_str()) {
        let _ = clear_pending_host_login(root);
        return Ok(ApplyPendingOutcome::AlreadyLive {
            target: pending.target,
        });
    }

    let target_slot = slot_dir(root, &pending.target);
    let slot_exists = state["accounts"].get(&pending.target).is_some();
    let auth_failed = slot_exists
        && slot_is_auth_failed(&target_slot, &quota_cache["accounts"][&pending.target]);
    if !slot_exists || !slot_has_core_token(&target_slot) || auth_failed {
        let _ = clear_pending_host_login(root);
        return Ok(ApplyPendingOutcome::ClearedWarning {
            target: pending.target.clone(),
            reason: "target_unavailable",
            message: format!(
                "[delegate] 警告：待切换主控目标槽位 {} 已失效或不存在，已取消预约并继续启动 agy。",
                pending.target
            ),
        });
    }

    if live_slot_id.is_none() && home_has_any_live_creds(home_dir) {
        let _ = clear_pending_host_login(root);
        return Ok(ApplyPendingOutcome::ClearedWarning {
            target: pending.target.clone(),
            reason: "untracked_live_credentials",
            message: format!(
                "[delegate] 警告：当前 ~/.gemini 凭据未纳入号池，已跳过并取消待切换主控预约（目标：{}）；请先导入或手动执行 delegate agy login {} --force。",
                pending.target, pending.target
            ),
        });
    }

    let install =
        save_back_and_install_host_login(root, home_dir, &mut state, &pending.target, false)?;
    Ok(ApplyPendingOutcome::Applied {
        target: pending.target,
        install,
    })
}

pub(super) fn cmd_login(args: &[String]) -> Res<i32> {
    let (main_args, passthrough_args) = split_passthrough_args(args);
    let usage = "delegate agy login [<id>] [--reauth] [--force] [--cancel-pending] [--apply-pending] [--label TEXT] [--agy-bin PATH] [--json]";
    let (pos, flags, kv) = parse_simple(
        usage,
        &main_args,
        &["--reauth", "--force", "--cancel-pending", "--apply-pending", "--json"],
        &["--label", "--agy-bin", "--login-arg"],
    )?;
    if pos.len() > 1 {
        return Err("login accepts at most one positional <id>".into());
    }
    let reauth = has(&flags, "--reauth");
    let force = has(&flags, "--force");
    let cancel_pending = has(&flags, "--cancel-pending");
    let apply_pending = has(&flags, "--apply-pending");
    let json_out = has(&flags, "--json");

    if cancel_pending && apply_pending {
        return Err("cannot pass both --cancel-pending and --apply-pending".into());
    }
    if (cancel_pending || apply_pending) && (!pos.is_empty() || reauth) {
        return Err("--cancel-pending and --apply-pending do not accept <id> or --reauth".into());
    }

    let root = accounts_root();
    let home_dir = home();

    if cancel_pending {
        let pending_path = pending_host_login_path(&root);
        let (cleared, prev_target) = if pending_path.exists() {
            let _lock = acquire_accounts_lock(&root)?;
            let prev = load_pending_host_login(&root).map(|p| p.target);
            let cleared = clear_pending_host_login(&root)?;
            (cleared, prev)
        } else {
            (false, None)
        };
        let msg = match (&prev_target, cleared) {
            (Some(prev), true) => format!("已取消待切换主控预约（原目标：{prev}）"),
            (None, true) => "已取消待切换主控预约".to_string(),
            _ => "当前无待切换主控预约".to_string(),
        };
        if json_out {
            println!(
                "{}",
                json!({
                    "ok": true,
                    "clearedPending": cleared,
                    "previousPending": prev_target,
                    "message": msg,
                })
            );
        } else {
            println!("{msg}。");
        }
        return Ok(0);
    }

    if apply_pending {
        // Zero-overhead fast path when no pending file exists (no lock, no /proc scan).
        if !pending_host_login_path(&root).exists() {
            if json_out {
                println!("{}", json!({ "ok": true, "applied": false }));
            }
            return Ok(0);
        }
        let quota_cache = load_quota_cache();
        let wrapper_ancestors = current_process_shell_wrapper_ancestors();
        let outcome = apply_pending_host_login_in_with(&root, &home_dir, &quota_cache, || {
            detect_bare_running_agy_for_home(&home_dir)
                .into_iter()
                .filter(|p| !wrapper_ancestors.contains(&p.pid))
                .collect()
        })?;
        match outcome {
            ApplyPendingOutcome::NoPending => {
                if json_out {
                    println!("{}", json!({ "ok": true, "applied": false }));
                }
            }
            ApplyPendingOutcome::KeptDueToBareAgy { target, bare } => {
                let msg = format!(
                    "[delegate] 仍有 {} 个本机 agy 进程在运行，保留待切换主控预约（目标：{target}），待全部退出后下次启动生效。",
                    bare.len()
                );
                if json_out {
                    println!(
                        "{}",
                        json!({
                            "ok": true,
                            "applied": false,
                            "keptPending": true,
                            "pendingHostLogin": target,
                            "runningAgy": bare.iter().map(running_agy_to_json).collect::<Vec<_>>(),
                            "message": msg,
                        })
                    );
                } else {
                    eprintln!("{msg}");
                }
            }
            ApplyPendingOutcome::AlreadyLive { target } => {
                if json_out {
                    println!(
                        "{}",
                        json!({
                            "ok": true,
                            "applied": false,
                            "clearedPending": true,
                            "target": target,
                            "message": format!("{target} 已是当前主控登录（已清理预约）"),
                        })
                    );
                }
            }
            ApplyPendingOutcome::ClearedWarning {
                target,
                reason,
                message,
            } => {
                if json_out {
                    println!(
                        "{}",
                        json!({
                            "ok": true,
                            "applied": false,
                            "clearedPending": true,
                            "reason": reason,
                            "target": if target.is_empty() { Value::Null } else { json!(target) },
                            "message": message,
                        })
                    );
                } else {
                    eprintln!("{message}");
                }
            }
            ApplyPendingOutcome::Applied { target, install } => {
                if json_out {
                    println!(
                        "{}",
                        json!({
                            "ok": true,
                            "applied": true,
                            "id": target,
                            "savedBackSlot": install.saved_back_id,
                            "savedBackFiles": install.saved_back_files,
                            "installedFiles": install.installed,
                            "message": format!("主控登录已自动切换至 {target}（~/.gemini）"),
                        })
                    );
                } else {
                    eprintln!("[delegate] 主控登录已自动切换至 {target}（~/.gemini）");
                }
            }
        }
        return Ok(0);
    }

    // No <id>: list pool accounts (masked emails), highlight local login & delegate selection, print usage.
    let Some(target_id) = pos.first() else {
        if reauth {
            return Err("--reauth requires <id> (usage: delegate agy login <id> --reauth)".into());
        }
        let state = load_state(&root);
        let live = live_email(&home_dir).unwrap_or_default();
        let live_slot_id = find_slot_by_email(&state, &live);
        let pending_host_login = effective_pending_host_login(&root, live_slot_id.as_deref());
        let live_masked = if live.is_empty() {
            String::new()
        } else {
            mask_email(&live)
        };
        let is_auto = is_auto_mode_state(&state);
        let active_id = state["active"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let mut rows: Vec<Value> = Vec::new();
        let quota_cache = load_quota_cache();
        if let Some(map) = state["accounts"].as_object() {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for id in keys {
                let entry = &map[id];
                let sdir = slot_dir(&root, id);
                let email = {
                    let stored = s(entry, "email");
                    if !stored.is_empty() {
                        stored.to_string()
                    } else {
                        slot_email(&sdir).unwrap_or_default()
                    }
                };
                let masked = if email.is_empty() {
                    "-".to_string()
                } else {
                    mask_email(&email)
                };
                let is_live = live_slot_id.as_deref() == Some(id.as_str());
                let is_pending_host = pending_host_login.as_deref() == Some(id.as_str());
                let is_delegate_selected = !is_auto && active_id.as_deref() == Some(id.as_str());
                let is_auth_failed = slot_is_auth_failed(&sdir, &quota_cache["accounts"][id]);
                rows.push(json!({
                    "id": id,
                    "maskedEmail": masked,
                    "isLive": is_live,
                    "isPendingHost": is_pending_host,
                    "isDelegateSelected": is_delegate_selected,
                    "authFailed": is_auth_failed,
                }));
            }
        }
        if json_out {
            println!(
                "{}",
                json!({
                    "ok": true,
                    "liveSlot": live_slot_id,
                    "pendingHostLogin": pending_host_login,
                    "liveEmailMasked": live_masked,
                    "delegateMode": if is_auto { "auto" } else { "fixed" },
                    "delegateActive": active_id,
                    "accounts": rows,
                })
            );
            return Ok(0);
        }
        let live_desc = live_slot_id
            .as_deref()
            .map(str::to_string)
            .or_else(|| (!live_masked.is_empty()).then_some(live_masked.clone()))
            .unwrap_or_else(|| "无".to_string());
        let del_desc = if is_auto {
            "auto".to_string()
        } else {
            active_id
                .as_deref()
                .map(|id| format!("{id}（固定）"))
                .unwrap_or_else(|| "无".to_string())
        };
        if let Some(ref pending) = pending_host_login {
            println!("主控登录（~/.gemini）：{live_desc}（已预约下次启动切换至 {pending}）");
        } else {
            println!("主控登录（~/.gemini）：{live_desc}");
        }
        println!("委派选号：{del_desc}");
        if rows.is_empty() {
            println!("号池暂无账号。");
        } else {
            println!("号池账号：");
            for r in &rows {
                let id = s(r, "id");
                let masked = s(r, "maskedEmail");
                let mut tags = Vec::new();
                if b(r, "isLive") {
                    tags.push("主控登录");
                }
                if b(r, "isPendingHost") {
                    tags.push("待切主控");
                }
                if b(r, "isDelegateSelected") {
                    tags.push("委派选中");
                }
                if b(r, "authFailed") {
                    tags.push("⚠ 登录已失效");
                }
                let tag_str = if tags.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", tags.join(" / "))
                };
                println!("  {id:<16} {masked:<24}{tag_str}");
            }
        }
        println!("用法：delegate agy login <id> [--reauth] [--force] | --cancel-pending");
        return Ok(0);
    };

    if target_id.eq_ignore_ascii_case(AUTO_ACCOUNT_ID) {
        return Err("account slot id \"auto\" is reserved for automatic selection mode".into());
    }
    validate_id(target_id)?;

    let pre_state = load_state(&root);
    let slot_exists = pre_state["accounts"].get(target_id).is_some();
    let target_slot = slot_dir(&root, target_id);
    let pre_quota_cache = load_quota_cache();
    let auth_failed_reauth = slot_exists
        && slot_is_auth_failed(&target_slot, &pre_quota_cache["accounts"][target_id]);
    let needs_oauth = !slot_exists || reauth || auth_failed_reauth;

    // When a bare (non-overlay) agy is running and !force:
    // - OAuth / --reauth / missing-slot still rejects with bare_agy_running as before.
    // - Switching to an existing valid slot defers via pending-host-login.json (or clears pending
    //   when target_id is already the current host login), keeping untracked-creds refusal intact.
    if !force {
        let bare = detect_bare_running_agy_for_home(&home_dir);
        if !bare.is_empty() {
            if needs_oauth {
                let msg = format_bare_agy_running_error(&bare);
                if json_out {
                    println!(
                        "{}",
                        json!({
                            "ok": false,
                            "error": "bare_agy_running",
                            "message": msg,
                            "runningAgy": bare.iter().map(running_agy_to_json).collect::<Vec<_>>(),
                        })
                    );
                } else {
                    eprintln!("{msg}");
                }
                return Ok(1);
            }
            if !slot_has_core_token(&target_slot) {
                return Err(format!(
                    "account slot {target_id:?} is missing core OAuth credential files (pass --reauth to sign in again)"
                ));
            }
            match defer_host_login_in(&root, &home_dir, target_id)? {
                DeferHostLoginOutcome::UntrackedLive {
                    message,
                    live_email,
                } => {
                    if json_out {
                        println!(
                            "{}",
                            json!({
                                "ok": false,
                                "error": "untracked_live_credentials",
                                "message": message,
                                "liveEmail": live_email,
                            })
                        );
                    } else {
                        eprintln!("delegate agy login: refused — {message}");
                    }
                    return Ok(1);
                }
                DeferHostLoginOutcome::AlreadyCurrentHost { cleared_pending } => {
                    let msg = if cleared_pending {
                        format!("{target_id} 已是当前主控登录（已取消待切换预约）")
                    } else {
                        format!("{target_id} 已是当前主控登录")
                    };
                    if json_out {
                        println!(
                            "{}",
                            json!({
                                "ok": true,
                                "clearedPending": cleared_pending,
                                "deferred": false,
                                "id": target_id,
                                "currentHost": target_id,
                                "message": msg,
                            })
                        );
                    } else {
                        println!("{msg}。");
                    }
                    return Ok(0);
                }
                DeferHostLoginOutcome::Deferred {
                    previous_host,
                    current_host_display,
                } => {
                    let msg = format!(
                        "已预约主控切换至 {target_id}（下次启动 agy 生效；当前主控仍为 {current_host_display}）"
                    );
                    if json_out {
                        println!(
                            "{}",
                            json!({
                                "ok": true,
                                "deferred": true,
                                "pendingHostLogin": target_id,
                                "currentHost": previous_host,
                                "runningAgy": bare.iter().map(running_agy_to_json).collect::<Vec<_>>(),
                                "message": msg,
                            })
                        );
                    } else {
                        println!("{msg}");
                        println!(
                            "提示：如需立即强制写入 ~/.gemini，运行 `delegate agy login {target_id} --force`；取消预约运行 `delegate agy login --cancel-pending`。"
                        );
                    }
                    return Ok(0);
                }
            }
        }
    }

    let mut did_oauth = false;

    if needs_oauth {
        let agy_bin = resolve_agy_bin(value(&kv, "--agy-bin"))?;
        let label_opt = value(&kv, "--label");
        let mut login_args: Vec<String> = kv
            .iter()
            .filter(|(k, _)| k == "--login-arg")
            .map(|(_, v)| v.clone())
            .collect();
        login_args.extend(passthrough_args);
        let _ = run_isolated_agy_oauth_to_slot(
            &agy_bin,
            &home_dir,
            &root,
            Some(target_id),
            label_opt,
            slot_exists, // overwrite when reauth on existing slot
            &login_args,
            json_out,
            "delegate agy login",
        )?;
        let _ = clear_slot_auth_failed_in(&state_dir(), target_id);
        did_oauth = true;

        // Re-check bare agy processes before writing ~/.gemini in case one started during OAuth.
        if !force {
            let bare = detect_bare_running_agy_for_home(&home_dir);
            if !bare.is_empty() {
                let msg = format_bare_agy_running_error(&bare);
                if json_out {
                    println!(
                        "{}",
                        json!({
                            "ok": false,
                            "error": "bare_agy_running",
                            "message": msg,
                            "runningAgy": bare.iter().map(running_agy_to_json).collect::<Vec<_>>(),
                        })
                    );
                } else {
                    eprintln!("{msg}");
                }
                return Ok(1);
            }
        }
    } else if !slot_has_core_token(&target_slot) {
        return Err(format!(
            "account slot {target_id:?} is missing core OAuth credential files (pass --reauth to sign in again)"
        ));
    }

    let _lock = acquire_accounts_lock(&root)?;
    let mut state = load_state(&root);
    if state["accounts"].get(target_id).is_none() || !slot_has_core_token(&target_slot) {
        return Err(format!(
            "account slot {target_id:?} is unavailable or missing core OAuth credential files"
        ));
    }

    let current_live_email = live_email(&home_dir).unwrap_or_default();
    let save_back_owner = find_slot_by_email(&state, &current_live_email);

    if save_back_owner.is_none() && home_has_any_live_creds(&home_dir) && !force {
        let msg = if current_live_email.is_empty() {
            "live ~/.gemini credentials exist but do not match any saved slot; import/save them first or pass --force".to_string()
        } else {
            format!(
                "live ~/.gemini account ({}) is not tracked in any saved slot; import/save it first or pass --force",
                mask_email(&current_live_email)
            )
        };
        if json_out {
            println!(
                "{}",
                json!({
                    "ok": false,
                    "error": "untracked_live_credentials",
                    "message": msg,
                    "liveEmail": current_live_email,
                })
            );
        } else {
            eprintln!("delegate agy login: refused — {msg}");
        }
        return Ok(1);
    }

    // If targeting the current host slot (without --reauth/--force) while a pending switch exists,
    // treat it as cancelling the pending switch without unnecessarily rewriting ~/.gemini.
    if !did_oauth
        && !force
        && save_back_owner.as_deref() == Some(target_id.as_str())
        && pending_host_login_path(&root).exists()
    {
        let cleared_pending = clear_pending_host_login(&root)?;
        let msg = format!("{target_id} 已是当前主控登录（已取消待切换预约）");
        if json_out {
            println!(
                "{}",
                json!({
                    "ok": true,
                    "clearedPending": cleared_pending,
                    "deferred": false,
                    "id": target_id,
                    "currentHost": target_id,
                    "message": msg,
                })
            );
        } else {
            println!("{msg}。");
        }
        return Ok(0);
    }

    let install =
        save_back_and_install_host_login(&root, &home_dir, &mut state, target_id, did_oauth)?;
    let saved_back_id = install.saved_back_id;
    let saved_back_files = install.saved_back_files;
    let installed = install.installed;

    let target_email = s(&state["accounts"][target_id], "email").to_string();
    let target_masked = if target_email.is_empty() {
        "email unknown".to_string()
    } else {
        mask_email(&target_email)
    };
    let is_auto = is_auto_mode_state(&state);
    let del_active = state["active"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if json_out {
        println!(
            "{}",
            json!({
                "ok": true,
                "id": target_id,
                "email": target_email,
                "maskedEmail": target_masked,
                "reauthenticated": did_oauth,
                "savedBackSlot": saved_back_id,
                "savedBackFiles": saved_back_files,
                "installedFiles": installed,
                "delegateMode": if is_auto { "auto" } else { "fixed" },
                "delegateActive": del_active,
            })
        );
    } else {
        let saved_note = match saved_back_id {
            Some(ref prev) if saved_back_files > 0 => {
                format!("（已将原登录 {prev} 的 {saved_back_files} 份凭据存回槽位）")
            }
            _ => String::new(),
        };
        println!(
            "主控登录（~/.gemini）已切为 {target_id}（{target_masked}，已写入 {installed} 份凭据）{saved_note}。"
        );
        let del_desc = if is_auto {
            "auto".to_string()
        } else {
            del_active
                .as_deref()
                .map(|a| format!("{a}（固定）"))
                .unwrap_or_else(|| "无".to_string())
        };
        println!("委派选号未改动：{del_desc}；要改用 `delegate agy account use <id|auto>`。");
        if did_oauth {
            println!("其他机器跑 lan-agent-sync 同步新槽位。");
        }
    }
    Ok(0)
}

