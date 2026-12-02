use super::*;

/// Minimal standard/URL-safe base64 decoder (ignores ASCII whitespace, optional `=` padding).
pub fn decode_base64(input: &str) -> Res<Vec<u8>> {
    let mut vals: Vec<u8> = Vec::with_capacity(input.len());
    let mut padding = 0usize;
    for b in input.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            padding += 1;
            continue;
        }
        if padding > 0 {
            return Err("invalid base64: data after padding".into());
        }
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return Err(format!("invalid base64 byte: 0x{b:02x}")),
        };
        vals.push(v);
    }
    if vals.len() % 4 == 1 {
        return Err("invalid base64 length".into());
    }
    let mut out = Vec::with_capacity((vals.len() * 3) / 4);
    for chunk in vals.chunks(4) {
        let a = chunk[0] as u32;
        let b = chunk[1] as u32;
        let c = chunk.get(2).copied().unwrap_or(0) as u32;
        let d = chunk.get(3).copied().unwrap_or(0) as u32;
        let n = (a << 18) | (b << 12) | (c << 6) | d;
        out.push(((n >> 16) & 0xff) as u8);
        if chunk.len() > 2 {
            out.push(((n >> 8) & 0xff) as u8);
        }
        if chunk.len() > 3 {
            out.push((n & 0xff) as u8);
        }
    }
    Ok(out)
}

/// Decode one `agy-swap` `vault.json` value into its underlying JSON object.
/// Supports `go-keyring-base64:<b64>`, plain JSON strings, and raw base64 JSON.
pub fn decode_vault_entry(raw_val: &str) -> Res<Value> {
    let trimmed = raw_val.trim();
    if let Some(b64) = trimmed.strip_prefix("go-keyring-base64:") {
        let bytes = decode_base64(b64)?;
        let text = String::from_utf8(bytes).map_err(|_| "vault entry is not valid UTF-8")?;
        return serde_json::from_str::<Value>(&text)
            .map_err(|_| "vault entry decoded payload is not valid JSON".into());
    }
    if trimmed.starts_with('{') {
        return serde_json::from_str::<Value>(trimmed)
            .map_err(|_| "vault entry is not valid JSON".into());
    }
    let bytes = decode_base64(trimmed)?;
    let text = String::from_utf8(bytes).map_err(|_| "vault entry is not valid UTF-8")?;
    serde_json::from_str::<Value>(&text)
        .map_err(|_| "vault entry decoded payload is not valid JSON".into())
}

fn synthesize_oauth_creds(vault_obj: &Value) -> Value {
    let tok = &vault_obj["token"];
    let access_token = s(tok, "access_token");
    let refresh_token = s(tok, "refresh_token");
    let id_token = s(tok, "id_token");
    let scope = s(tok, "scope");
    let token_type = {
        let t = s(tok, "token_type");
        if t.is_empty() {
            "Bearer"
        } else {
            t
        }
    };
    let expiry_date = tok["expiry_date"].as_i64().unwrap_or(0);
    json!({
        "access_token": access_token,
        "expiry_date": expiry_date,
        "id_token": id_token,
        "refresh_token": refresh_token,
        "scope": scope,
        "token_type": token_type,
    })
}

pub(super) fn cmd_import_agy_swap(args: &[String]) -> Res<i32> {
    let usage = "delegate agy account import-agy-swap [--dry-run] [--source DIR] [--overwrite] [--json]";
    let (pos, flags, kv) = parse_simple(
        usage,
        args,
        &["--dry-run", "--overwrite", "--json"],
        &["--source"],
    )?;
    if !pos.is_empty() {
        return Err(unrecognized_arg(
            &pos.join(" "),
            &["--dry-run", "--overwrite", "--json", "--source"],
            usage,
        ));
    }
    let dry_run = has(&flags, "--dry-run");
    let overwrite = has(&flags, "--overwrite");
    let json_out = has(&flags, "--json");

    let home_dir = home();
    let source_dir = value(&kv, "--source")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir.join(".gemini/agy-swap"));
    let vault_path = source_dir.join("vault.json");
    if !vault_path.is_file() {
        return Err(format!(
            "agy-swap vault not found: {}",
            vault_path.display()
        ));
    }
    let vault_raw = fs::read_to_string(&vault_path)
        .map_err(|e| format!("read {}: {e}", vault_path.display()))?;
    let vault: Value = serde_json::from_str(&vault_raw)
        .map_err(|_| format!("invalid JSON in {}", vault_path.display()))?;
    let vault_map = vault
        .as_object()
        .ok_or_else(|| format!("{} must be a JSON object", vault_path.display()))?;

    let swap_accounts = json(source_dir.join("accounts.json"));
    let current_live_email = live_email(&home_dir).unwrap_or_default();
    let live_scope_path = home_dir.join(".config/antigravity/credential-user-scope");

    // Collect entries deterministically sorted by email.
    let mut parsed_entries: BTreeMap<String, (Value, String)> = BTreeMap::new();
    for (k, v) in vault_map {
        let Some(key_email) = k.strip_prefix("account:") else {
            continue;
        };
        let Some(raw_str) = v.as_str() else {
            return Err(format!("vault entry for {key_email} is not a string"));
        };
        let decoded = decode_vault_entry(raw_str)
            .map_err(|e| format!("failed to decode vault entry for {key_email}: {e}"))?;
        let tok = &decoded["token"];
        if s(tok, "refresh_token").is_empty() && s(tok, "access_token").is_empty() {
            return Err(format!(
                "vault entry for {key_email} has neither refresh_token nor access_token"
            ));
        }
        let email = {
            let e = s(&decoded, "id_token_email");
            if !e.is_empty() {
                e.to_string()
            } else {
                key_email.to_string()
            }
        };
        let label = swap_accounts
            .get(&email)
            .or_else(|| swap_accounts.get(key_email))
            .map(|meta| s(meta, "name").to_string())
            .unwrap_or_default();
        parsed_entries.insert(email, (decoded, label));
    }

    if parsed_entries.is_empty() {
        return Err(format!(
            "no `account:<email>` entries found in {}",
            vault_path.display()
        ));
    }

    let root = accounts_root();
    let _lock = if dry_run {
        None
    } else {
        Some(acquire_accounts_lock(&root)?)
    };
    let mut state = load_state(&root);
    if !state["accounts"].is_object() {
        state["accounts"] = json!({});
    }

    let mut planned_existing = state["accounts"].as_object().cloned().unwrap_or_default();
    let mut report: Vec<Value> = Vec::new();
    let mut imported_count = 0usize;
    let mut skipped_count = 0usize;
    let now = iso();

    for (email, (decoded_tok, label)) in &parsed_entries {
        let existing_id = find_slot_by_email(&state, email);
        let (slot_id, action) = match existing_id {
            Some(eid) if !overwrite => (eid, "skip"),
            Some(eid) => (eid, "overwrite"),
            None => {
                let id = derive_id(email, &planned_existing);
                planned_existing.insert(id.clone(), json!({"email": email}));
                (id, "create")
            }
        };

        let matches_live =
            !current_live_email.is_empty() && current_live_email.eq_ignore_ascii_case(email);
        let include_scope = matches_live && live_scope_path.is_file();
        let mut files = vec![
            "oauth_creds.json",
            "google_accounts.json",
            "jetski-standalone-oauth-token",
            "antigravity-cli-oauth-token",
            "antigravity-oauth-token",
        ];
        if include_scope {
            files.push("credential-user-scope");
        }

        if !dry_run {
            if action == "skip" {
                skipped_count += 1;
            } else {
                let sdir = slot_dir(&root, &slot_id);
                ensure_dir_mode(&sdir, 0o700)?;

                let jetski_bytes = format!(
                    "{}\n",
                    serde_json::to_string_pretty(decoded_tok).map_err(|e| e.to_string())?
                );
                let oauth_bytes = format!(
                    "{}\n",
                    serde_json::to_string_pretty(&synthesize_oauth_creds(decoded_tok))
                        .map_err(|e| e.to_string())?
                );
                let google_accounts_bytes = format!(
                    "{}\n",
                    serde_json::to_string_pretty(&json!({"active": email, "old": []}))
                        .map_err(|e| e.to_string())?
                );

                write_secret_0600(
                    &sdir.join("jetski-standalone-oauth-token"),
                    jetski_bytes.as_bytes(),
                    true,
                )?;
                write_secret_0600(
                    &sdir.join("antigravity-cli-oauth-token"),
                    jetski_bytes.as_bytes(),
                    true,
                )?;
                write_secret_0600(
                    &sdir.join("antigravity-oauth-token"),
                    jetski_bytes.as_bytes(),
                    true,
                )?;
                write_secret_0600(&sdir.join("oauth_creds.json"), oauth_bytes.as_bytes(), true)?;
                write_secret_0600(
                    &sdir.join("google_accounts.json"),
                    google_accounts_bytes.as_bytes(),
                    true,
                )?;
                if include_scope {
                    let scope_bytes = fs::read(&live_scope_path)
                        .map_err(|e| format!("read {}: {e}", live_scope_path.display()))?;
                    write_secret_0600(&sdir.join("credential-user-scope"), &scope_bytes, true)?;
                }

                // If this account is currently live, also capture any newer live token files without mutating live $HOME.
                if matches_live {
                    let _ = save_live_to_slot_checked(&home_dir, &sdir, email)?;
                }

                let existing_added = state["accounts"][&slot_id]["addedAt"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| now.clone());
                let last_used = if matches_live {
                    now.clone()
                } else {
                    state["accounts"][&slot_id]["lastUsedAt"]
                        .as_str()
                        .unwrap_or("")
                        .to_string()
                };
                let next_gen = slot_login_gen(&state, &slot_id).saturating_add(1);
                state["accounts"][&slot_id] = json!({
                    "id": slot_id,
                    "email": email,
                    "label": label,
                    "addedAt": existing_added,
                    "lastUsedAt": last_used,
                    "lastSyncedAt": now,
                    "loginGen": next_gen,
                    "source": "import-agy-swap",
                });
                if matches_live && state["active"].as_str().is_none_or(str::is_empty) {
                    state["active"] = json!(slot_id);
                }
                imported_count += 1;
            }
        }

        report.push(json!({
            "id": slot_id,
            "email": email,
            "label": label,
            "action": action,
            "matchesLive": matches_live,
            "files": files,
            "fileCount": files.len(),
        }));
    }

    if !dry_run {
        state["schemaVersion"] = json!(SCHEMA_VERSION);
        save_state(&root, &state)?;
    }

    if json_out {
        println!(
            "{}",
            json!({
                "ok": true,
                "dryRun": dry_run,
                "source": source_dir.to_string_lossy(),
                "destination": root.to_string_lossy(),
                "active": state["active"],
                "imported": imported_count,
                "skipped": skipped_count,
                "slots": report,
            })
        );
    } else if dry_run {
        println!(
            "dry-run: would import {} agy-swap account(s) from {} into {}:",
            report.len(),
            source_dir.display(),
            root.display()
        );
        for item in &report {
            let live_tag = if b(item, "matchesLive") {
                " [matches live ~/.gemini]"
            } else {
                ""
            };
            let lbl = s(item, "label");
            let lbl_part = if lbl.is_empty() {
                String::new()
            } else {
                format!(" ({lbl})")
            };
            println!(
                "  [{}] {}  {}{}{} ({} files)",
                s(item, "action"),
                s(item, "id"),
                s(item, "email"),
                lbl_part,
                live_tag,
                item["fileCount"].as_u64().unwrap_or(0)
            );
        }
        println!("No files were modified and no tokens were printed.");
        println!("Next: delegate agy account import-agy-swap");
    } else {
        println!(
            "imported {} slot(s) ({} skipped) into {} (active: {}, agy-swap source left intact).",
            imported_count,
            skipped_count,
            root.display(),
            state["active"].as_str().unwrap_or("none")
        );
        for item in &report {
            println!(
                "  [{}] {}  {} ({} files)",
                s(item, "action"),
                s(item, "id"),
                s(item, "email"),
                item["fileCount"].as_u64().unwrap_or(0)
            );
        }
        println!("Next: delegate agy account list | delegate agy account restore-entry --dry-run");
    }
    Ok(0)
}

fn classify_entry(entry: &Path) -> String {
    match fs::symlink_metadata(entry) {
        Err(_) => "missing".to_string(),
        Ok(meta) if meta.file_type().is_symlink() => {
            let target = fs::read_link(entry)
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            format!("symlink -> {target}")
        }
        Ok(_) => {
            let text = read(entry);
            if text.contains("agy-swap") {
                "agy-swap wrapper".to_string()
            } else if text.contains("Managed by delegate") {
                "delegate wrapper".to_string()
            } else if text.starts_with("#!") {
                "shell wrapper".to_string()
            } else {
                "binary".to_string()
            }
        }
    }
}

pub(super) fn build_agy_entry_wrapper(wrapper_exec_target: &str) -> String {
    format!(
        "#!/bin/sh\n\
         # Managed by delegate (direct exec, no agy-swap)\n\
         if [ -z \"${{DELEGATE_AGY_HOME_OVERLAY:-}}\" ] && [ -z \"${{DELEGATE_AGY_REAL_HOME:-}}\" ] && [ -z \"${{DELEGATE_AGENT:-}}\" ] && [ -f \"${{XDG_CONFIG_HOME:-$HOME/.config}}/delegate/agy-accounts/pending-host-login.json\" ]; then\n\
         \x20 if [ -x \"$HOME/.gemini/config/skills/delegate/bin/delegate\" ]; then \"$HOME/.gemini/config/skills/delegate/bin/delegate\" agy login --apply-pending || true; elif command -v delegate >/dev/null 2>&1; then delegate agy login --apply-pending || true; fi\n\
         fi\n\
         exec {wrapper_exec_target} \"$@\"\n"
    )
}

pub(super) fn cmd_restore_entry(args: &[String]) -> Res<i32> {
    let usage = "delegate agy account restore-entry [--dry-run] [--force] [--mode wrapper|symlink] [--entry PATH] [--real-bin PATH] [--json]";
    let (pos, flags, kv) = parse_simple(
        usage,
        args,
        &["--dry-run", "--force", "--json"],
        &["--mode", "--entry", "--real-bin"],
    )?;
    if !pos.is_empty() {
        return Err(unrecognized_arg(
            &pos.join(" "),
            &["--dry-run", "--force", "--json", "--mode", "--entry", "--real-bin"],
            usage,
        ));
    }
    let dry_run = has(&flags, "--dry-run");
    let force = has(&flags, "--force");
    let json_out = has(&flags, "--json");
    let mode = value(&kv, "--mode").unwrap_or("wrapper");
    if !matches!(mode, "wrapper" | "symlink") {
        return Err(format!("--mode must be `wrapper` or `symlink`, got {mode:?}"));
    }

    let home_dir = home();
    let entry = value(&kv, "--entry")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir.join(".local/bin/agy"));
    let real_bin = value(&kv, "--real-bin")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir.join(".local/libexec/agy"));

    if !is_executable_file(&real_bin) {
        return Err(format!(
            "real agy binary not found or not executable: {}",
            real_bin.display()
        ));
    }

    let current_kind = classify_entry(&entry);
    let backup = PathBuf::from(format!("{}.bak-agy-swap", entry.display()));
    let default_real = home_dir.join(".local/libexec/agy");
    let wrapper_exec_target = if real_bin == default_real {
        "\"$HOME/.local/libexec/agy\"".to_string()
    } else {
        shell_quote(&real_bin.to_string_lossy())
    };
    let wrapper_content = build_agy_entry_wrapper(&wrapper_exec_target);

    if dry_run {
        if json_out {
            println!(
                "{}",
                json!({
                    "ok": true,
                    "dryRun": true,
                    "mode": mode,
                    "entry": entry.to_string_lossy(),
                    "realBin": real_bin.to_string_lossy(),
                    "currentState": current_kind,
                    "backupPath": backup.to_string_lossy(),
                })
            );
        } else {
            println!("dry-run: restore agy entry point");
            println!("  entry:    {} (currently: {current_kind})", entry.display());
            println!("  real bin: {}", real_bin.display());
            println!("  mode:     {mode}");
            println!("  backup:   {}", backup.display());
            println!("Next: delegate agy account restore-entry --mode {mode}");
        }
        return Ok(0);
    }

    let running = detect_running_agy_for_home(&home_dir);
    if !running.is_empty() && !force {
        if json_out {
            let procs: Vec<Value> = running
                .iter()
                .map(|p| json!({"pid": p.pid, "run": p.delegate_run, "cmdline": p.cmdline}))
                .collect();
            println!(
                "{}",
                json!({
                    "ok": false,
                    "error": "running_agy_processes",
                    "message": format!("refused while {} agy process(es) are running (pass --force to override)", running.len()),
                    "runningAgy": procs,
                })
            );
        } else {
            eprintln!(
                "delegate agy account restore-entry: refused — {} agy process(es) running in this HOME:",
                running.len()
            );
            for p in &running {
                eprintln!("{}", format_running_proc_line(p));
            }
            eprintln!("Wait for them to finish or pass --force.");
        }
        return Ok(1);
    }

    let root = accounts_root();
    let _lock = acquire_accounts_lock(&root)?;

    let mut backed_up = false;
    if fs::symlink_metadata(&entry).is_ok()
        && current_kind != "delegate wrapper"
        && !backup.exists()
    {
        if fs::symlink_metadata(&entry)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            if let Ok(target) = fs::read_link(&entry) {
                let _ = std::os::unix::fs::symlink(target, &backup);
                backed_up = true;
            }
        } else {
            fs::copy(&entry, &backup)
                .map_err(|e| format!("backup {} -> {}: {e}", entry.display(), backup.display()))?;
            backed_up = true;
        }
    }

    if mode == "wrapper" {
        write_executable_0755(&entry, wrapper_content.as_bytes())?;
    } else {
        if let Some(parent) = entry.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        let tmp = atomic_tmp_path(&entry);
        std::os::unix::fs::symlink(&real_bin, &tmp)
            .map_err(|e| format!("symlink {}: {e}", tmp.display()))?;
        if let Err(err) = fs::rename(&tmp, &entry) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("rename {} -> {}: {err}", tmp.display(), entry.display()));
        }
    }

    if json_out {
        println!(
            "{}",
            json!({
                "ok": true,
                "mode": mode,
                "entry": entry.to_string_lossy(),
                "realBin": real_bin.to_string_lossy(),
                "previousState": current_kind,
                "backedUp": backed_up,
                "backupPath": backup.to_string_lossy(),
            })
        );
    } else {
        println!(
            "restored {} ({mode} -> {})",
            entry.display(),
            real_bin.display()
        );
        if backed_up {
            println!("backup saved: {}", backup.display());
        }
        println!("rollback: mv -f {} {}", backup.display(), entry.display());
    }
    Ok(0)
}

