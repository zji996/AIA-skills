use super::*;

#[test]
fn base64_decodes_standard_and_vault_prefix() {
    // "eyJmb28iOiJiYXIifQ==" -> {"foo":"bar"}
    let raw = decode_base64("eyJmb28iOiJiYXIifQ==").unwrap();
    assert_eq!(String::from_utf8(raw).unwrap(), r#"{"foo":"bar"}"#);

    let v = decode_vault_entry("go-keyring-base64:eyJmb28iOiJiYXIifQ==").unwrap();
    assert_eq!(v["foo"], "bar");

    let plain = decode_vault_entry(r#"{"foo":"baz"}"#).unwrap();
    assert_eq!(plain["foo"], "baz");

    assert!(decode_base64("not!valid").is_err());
}

#[test]
fn validate_and_derive_account_ids() {
    assert!(validate_id("work").is_ok());
    assert!(validate_id("acct_1.test-a").is_ok());
    for bad in ["", ".", "..", ".hidden", "a/b", "a..b", "a b"] {
        assert!(validate_id(bad).is_err(), "expected error for {bad:?}");
    }

    let mut existing = Map::new();
    let id1 = derive_id("Alice.Dev+1@example.test", &existing);
    assert_eq!(id1, "alice-dev-1");
    existing.insert(id1.clone(), json!({}));
    let id2 = derive_id("Alice.Dev+1@other.test", &existing);
    assert_eq!(id2, "alice-dev-1-2");
}

#[test]
fn agy_process_matcher_excludes_wrapper_tools_and_delegate() {
    assert!(is_agy_argv(
        &["/home/u/.local/libexec/agy".into(), "--model".into()],
        None
    ));
    assert!(is_agy_argv(
        &["/bin/sh".into(), "/home/u/.local/bin/agy".into(), "--print".into()],
        None
    ));
    assert!(is_agy_argv(
        &["custom".into()],
        Some(Path::new("/home/u/.local/libexec/agy"))
    ));
    assert!(!is_agy_argv(&["agy-swap".into()], None));
    assert!(!is_agy_argv(
        &["/home/u/.local/bin/delegate".into(), "agy".into(), "account".into(), "use".into()],
        None
    ));
    assert!(!is_agy_argv(&["grep".into(), "agy".into()], None));
}

#[test]
fn parse_agy_usage_handles_standard_ansi_missing_and_unknown_lines() {
    let raw = "\
\x1b[1mAccount Usage\x1b[0m
Gemini Models\tWeekly Limit Remaining\t97%\t2026-11-30T20:09:03Z
Claude and GPT models\tFive Hour Limit Remaining\t92%\t2026-11-24T07:32:40Z
Gemini Models\tFive Hour Limit Remaining\t88.5%
Experimental Pool\tDaily Limit Remaining\t60%\t2026-11-25T00:00:00Z
Some unexpected warning line without tabs
BadRow\tWeekly Limit Remaining\tnot-a-pct\t2026-11-30T00:00:00Z
";
    let parsed = parse_agy_usage_output(raw);
    assert_eq!(parsed.entries.len(), 4);
    assert_eq!(parsed.entries[0].pool, "Gemini Models");
    assert_eq!(parsed.entries[0].window, "weekly");
    assert_eq!(parsed.entries[0].remaining_pct, 97.0);
    assert_eq!(parsed.entries[0].reset_at, "2026-11-30T20:09:03Z");

    assert_eq!(parsed.entries[1].pool, "Claude and GPT models");
    assert_eq!(parsed.entries[1].window, "fiveHour");
    assert_eq!(parsed.entries[1].remaining_pct, 92.0);
    assert_eq!(parsed.entries[1].reset_at, "2026-11-24T07:32:40Z");

    // Missing 4th column (reset timestamp) is tolerated without error.
    assert_eq!(parsed.entries[2].pool, "Gemini Models");
    assert_eq!(parsed.entries[2].window, "fiveHour");
    assert_eq!(parsed.entries[2].remaining_pct, 88.5);
    assert_eq!(parsed.entries[2].reset_at, "");

    // Unknown window label still parsed with window = "other".
    assert_eq!(parsed.entries[3].pool, "Experimental Pool");
    assert_eq!(parsed.entries[3].window, "other");
    assert_eq!(parsed.entries[3].remaining_pct, 60.0);

    // Unknown / unparseable lines are preserved verbatim without error.
    assert_eq!(parsed.unknown_lines.len(), 3);
    assert_eq!(parsed.unknown_lines[0], "Account Usage");
    assert_eq!(parsed.unknown_lines[1], "Some unexpected warning line without tabs");
    assert!(parsed.unknown_lines[2].contains("not-a-pct"));

    // Empty / missing-all-rows input produces empty vectors without error.
    let empty = parse_agy_usage_output("\n   \n");
    assert!(empty.entries.is_empty());
    assert!(empty.unknown_lines.is_empty());
}

#[test]
fn enrich_quota_computes_age_and_reset_countdown() {
    let now = iso_epoch("2026-11-24T10:00:00Z").unwrap();
    let fetched = now - 185; // 3m 5s ago
    let raw = json!({
        "fetchedAt": "2026-11-24T09:56:55Z",
        "fetchedEpoch": fetched,
        "ok": true,
        "entries": [
            {
                "pool": "Gemini Models",
                "window": "fiveHour",
                "windowLabel": "Five Hour Limit Remaining",
                "remainingPct": 91.0,
                "resetAt": "2026-11-24T13:30:00Z"
            }
        ],
        "unknownLines": ["Note: beta quota"]
    });
    let enriched = enrich_quota_for_snapshot(&raw, now).unwrap();
    assert_eq!(enriched["ageSeconds"], 185);
    assert_eq!(enriched["entries"][0]["resetInSeconds"], 3 * 3600 + 30 * 60);
    assert_eq!(enriched["unknownLines"][0], "Note: beta quota");
    assert_eq!(format_age_compact(185), "3m前");
    assert_eq!(format_countdown_compact(3 * 3600 + 30 * 60), "3h30m");
}

fn make_test_token_json(email: &str, access: &str, expiry: &str) -> Vec<u8> {
    serde_json::to_vec_pretty(&json!({
        "auth_method": "consumer",
        "id_token_email": email,
        "token": {
            "access_token": access,
            "refresh_token": format!("REF-{access}"),
            "expiry": expiry,
            "token_type": "Bearer"
        }
    }))
    .unwrap()
}

#[test]
fn cred_overlay_isolates_refresh_on_switch_and_saves_back_to_own_slot() {
    let base = TempHome::create().unwrap();
    let real_home = base.path.join("home");
    let real_cfg = real_home.join(".config");
    let root = real_cfg.join("delegate/agy-accounts");
    fs::create_dir_all(real_home.join(".gemini/antigravity-cli/conversations")).unwrap();
    fs::write(real_home.join(".gemini/settings.json"), r#"{"theme":"dark"}"#).unwrap();
    fs::write(real_home.join(".bashrc"), "# test\n").unwrap();
    fs::write(
        real_home.join(".gemini/antigravity-cli/conversations/c1.db"),
        "conv-data",
    )
    .unwrap();

    let alpha_slot = slot_dir(&root, "alpha");
    let beta_slot = slot_dir(&root, "beta");
    ensure_dir_mode(&alpha_slot, 0o700).unwrap();
    ensure_dir_mode(&beta_slot, 0o700).unwrap();
    let alpha_v1 = make_test_token_json("alpha@example.test", "ALPHA-V1", "2026-11-25T10:00:00Z");
    let beta_v1 = make_test_token_json("beta@example.test", "BETA-V1", "2026-11-25T10:00:00Z");
    write_secret_0600(&alpha_slot.join("antigravity-cli-oauth-token"), &alpha_v1, true).unwrap();
    write_secret_0600(&beta_slot.join("antigravity-cli-oauth-token"), &beta_v1, true).unwrap();
    install_slot_to_home(&alpha_slot, &real_home).unwrap();
    save_state(
        &root,
        &json!({
            "schemaVersion": SCHEMA_VERSION,
            "active": "alpha",
            "accounts": {
                "alpha": {"id": "alpha", "email": "alpha@example.test"},
                "beta": {"id": "beta", "email": "beta@example.test"},
            }
        }),
    )
    .unwrap();

    let (acct, overlay_opt) =
        AgyCredOverlay::prepare_active_for(&root, &real_home, &real_cfg).unwrap();
    assert_eq!(acct.as_deref(), Some("alpha"));
    let mut overlay = overlay_opt.expect("overlay should be created");
    let ov_path = overlay.overlay_home().to_path_buf();
    assert_ne!(ov_path, real_home);

    // Non-credential entries are symlinked back to real HOME.
    assert!(fs::symlink_metadata(ov_path.join(".bashrc"))
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(fs::symlink_metadata(ov_path.join(".gemini/settings.json"))
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(
        fs::symlink_metadata(ov_path.join(".gemini/antigravity-cli/conversations"))
            .unwrap()
            .file_type()
            .is_symlink()
    );

    // Credential file is a private regular 0600 file, NOT a symlink.
    let ov_tok = ov_path.join(".gemini/antigravity-cli/antigravity-oauth-token");
    let ov_tok_meta = fs::symlink_metadata(&ov_tok).unwrap();
    assert!(ov_tok_meta.file_type().is_file());
    assert_eq!(ov_tok_meta.permissions().mode() & 0o777, 0o600);

    // Simulate `delegate agy account use beta` while alpha's process is running.
    install_slot_to_home(&beta_slot, &real_home).unwrap();
    let mut st = load_state(&root);
    st["active"] = json!("beta");
    save_state(&root, &st).unwrap();

    // Simulate running alpha process refreshing its token inside its private overlay.
    let alpha_v2 = make_test_token_json("alpha@example.test", "ALPHA-V2", "2026-11-25T11:00:00Z");
    fs::write(&ov_tok, &alpha_v2).unwrap();

    // Process exits -> save back to alpha's slot WITHOUT touching live beta credentials.
    let saved = overlay.finish();
    assert_eq!(saved, 1);
    drop(overlay);
    assert!(!ov_path.exists(), "overlay HOME must be cleaned on drop");

    let live_doc: Value = serde_json::from_slice(
        &fs::read(real_home.join(".gemini/antigravity-cli/antigravity-oauth-token")).unwrap(),
    )
    .unwrap();
    assert_eq!(live_doc["id_token_email"], "beta@example.test");
    assert_eq!(live_doc["token"]["access_token"], "BETA-V1");

    let alpha_slot_doc: Value = serde_json::from_slice(
        &fs::read(alpha_slot.join("antigravity-cli-oauth-token")).unwrap(),
    )
    .unwrap();
    assert_eq!(alpha_slot_doc["token"]["access_token"], "ALPHA-V2");

    let beta_slot_doc: Value = serde_json::from_slice(
        &fs::read(beta_slot.join("antigravity-cli-oauth-token")).unwrap(),
    )
    .unwrap();
    assert_eq!(beta_slot_doc["token"]["access_token"], "BETA-V1");
}

#[test]
fn cred_overlay_never_touches_live_home_and_rejects_corrupt_or_mismatched() {
    let base = TempHome::create().unwrap();
    let real_home = base.path.join("home");
    let real_cfg = real_home.join(".config");
    let root = real_cfg.join("delegate/agy-accounts");
    fs::create_dir_all(real_home.join(".gemini/antigravity-cli")).unwrap();

    let alpha_slot = slot_dir(&root, "alpha");
    ensure_dir_mode(&alpha_slot, 0o700).unwrap();
    let alpha_v1 = make_test_token_json("alpha@example.test", "ALPHA-V1", "2026-11-25T10:00:00Z");
    write_secret_0600(&alpha_slot.join("antigravity-cli-oauth-token"), &alpha_v1, true).unwrap();
    // Put a NEWER token in real_home to prove prepare_active_for NEVER reverse-syncs from real_home!
    let live_newer =
        make_test_token_json("alpha@example.test", "LIVE-NEWER-V9", "2026-11-25T19:00:00Z");
    write_secret_0600(
        &real_home.join(".gemini/antigravity-cli/antigravity-oauth-token"),
        &live_newer,
        false,
    )
    .unwrap();
    save_state(
        &root,
        &json!({
            "schemaVersion": SCHEMA_VERSION,
            "active": "alpha",
            "accounts": {
                "alpha": {"id": "alpha", "email": "alpha@example.test", "loginGen": 1}
            }
        }),
    )
    .unwrap();

    // 0. Starting an overlay must NOT pull fresher credentials from real HOME into the slot.
    let (_, mut ov_check) =
        AgyCredOverlay::prepare_active_for(&root, &real_home, &real_cfg).unwrap();
    let slot_before: Value = serde_json::from_slice(
        &fs::read(alpha_slot.join("antigravity-cli-oauth-token")).unwrap(),
    )
    .unwrap();
    assert_eq!(slot_before["token"]["access_token"], "ALPHA-V1");
    let ov_seeded: Value = serde_json::from_slice(
        &fs::read(
            ov_check
                .as_ref()
                .unwrap()
                .overlay_home()
                .join(".gemini/antigravity-cli/antigravity-oauth-token"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(ov_seeded["token"]["access_token"], "ALPHA-V1");
    assert_eq!(ov_check.as_mut().unwrap().finish(), 0);
    drop(ov_check);

    // 1. Corrupt/truncated JSON or mismatched email must NOT overwrite the slot.
    let (_, mut ov_bad) = AgyCredOverlay::prepare_active_for(&root, &real_home, &real_cfg).unwrap();
    let bad = ov_bad.as_mut().unwrap();
    let bad_tok = bad.overlay_home().join(".gemini/antigravity-cli/antigravity-oauth-token");
    fs::write(&bad_tok, b"{truncated").unwrap();
    assert_eq!(bad.finish(), 0);
    drop(ov_bad);

    let (_, mut ov_mismatch) = AgyCredOverlay::prepare_active_for(&root, &real_home, &real_cfg).unwrap();
    let mm = ov_mismatch.as_mut().unwrap();
    let mm_tok = mm.overlay_home().join(".gemini/antigravity-cli/antigravity-oauth-token");
    fs::write(
        &mm_tok,
        make_test_token_json("other@example.test", "OTHER-V2", "2026-11-25T12:00:00Z"),
    )
    .unwrap();
    assert_eq!(mm.finish(), 0);
    drop(ov_mismatch);

    // 2. Valid refresh while still active updates ONLY the slot and NEVER touches real ~/.gemini!
    let (_, mut ov_ok) = AgyCredOverlay::prepare_active_for(&root, &real_home, &real_cfg).unwrap();
    let ok = ov_ok.as_mut().unwrap();
    let ok_tok = ok.overlay_home().join(".gemini/antigravity-cli/antigravity-oauth-token");
    fs::write(
        &ok_tok,
        make_test_token_json("alpha@example.test", "ALPHA-V3", "2026-11-25T12:00:00Z"),
    )
    .unwrap();
    assert_eq!(ok.finish(), 1);
    drop(ov_ok);

    let slot_doc: Value = serde_json::from_slice(
        &fs::read(alpha_slot.join("antigravity-cli-oauth-token")).unwrap(),
    )
    .unwrap();
    let live_doc: Value = serde_json::from_slice(
        &fs::read(real_home.join(".gemini/antigravity-cli/antigravity-oauth-token")).unwrap(),
    )
    .unwrap();
    assert_eq!(slot_doc["token"]["access_token"], "ALPHA-V3");
    assert_eq!(
        live_doc["token"]["access_token"], "LIVE-NEWER-V9",
        "delegate overlay finish must NEVER overwrite real HOME credentials"
    );
}

#[test]
fn parse_delegate_run_dir_distinguishes_author_and_reviewer_rounds() {
    let author = Path::new("/repo/.local/run/delegate/20261125-113402-sit-chair-fix");
    let (rdir, role, round) = parse_delegate_run_dir(author);
    assert_eq!(rdir, author);
    assert_eq!(role.as_deref(), Some("author"));
    assert_eq!(round, None);

    let rev = Path::new(
        "/repo/.local/run/delegate/20261125-112949-org-step4-signup/review/round-1",
    );
    let (rdir2, role2, round2) = parse_delegate_run_dir(rev);
    assert_eq!(rdir2, Path::new("/repo/.local/run/delegate/20261125-112949-org-step4-signup"));
    assert_eq!(role2.as_deref(), Some("reviewer"));
    assert_eq!(round2.as_deref(), Some("round-1"));
}

#[test]
fn extract_running_agy_meta_resolves_role_tier_mode_and_repo() {
    // 1. Standalone review run (`tier: "review"`) overrides default "author" to "review".
    let review_meta = json!({
        "name": "diff-audit",
        "tier": "review",
        "mode": "read-only",
        "sourceRepo": "/home/u/ws/norvane",
        "repo": "/home/u/ws/fallback",
    });
    let review = extract_running_agy_meta(&review_meta, Some("author".to_string()));
    assert_eq!(review.run_name.as_deref(), Some("diff-audit"));
    assert_eq!(review.role.as_deref(), Some("review"));
    assert_eq!(review.tier.as_deref(), Some("review"));
    assert_eq!(review.mode.as_deref(), Some("read-only"));
    assert_eq!(review.repo.as_deref(), Some("norvane"));

    // 2. Standalone scout run (`tier: "scout"`) overrides "author" to "scout"; `repo` basename extracted.
    let scout_meta = json!({
        "name": "map-cli",
        "tier": "scout",
        "mode": "read-only",
        "repo": "/home/u/ws/pi-rust/",
    });
    let scout = extract_running_agy_meta(&scout_meta, Some("author".to_string()));
    assert_eq!(scout.role.as_deref(), Some("scout"));
    assert_eq!(scout.tier.as_deref(), Some("scout"));
    assert_eq!(scout.mode.as_deref(), Some("read-only"));
    assert_eq!(scout.repo.as_deref(), Some("pi-rust"));

    // 3. Legacy read-only run without `tier` also maps to "scout" and falls back to `top`.
    let ro_meta = json!({
        "name": "legacy-ro",
        "mode": "read-only",
        "top": "/home/u/ws/aia-skills",
    });
    let ro = extract_running_agy_meta(&ro_meta, Some("author".to_string()));
    assert_eq!(ro.role.as_deref(), Some("scout"));
    assert_eq!(ro.tier, None);
    assert_eq!(ro.mode.as_deref(), Some("read-only"));
    assert_eq!(ro.repo.as_deref(), Some("aia-skills"));

    // 4. Write run (`tier: "write"`) stays "author" and prefers `worktreeSource` over `sourceRepo`/`repo`.
    let write_meta = json!({
        "name": "fix-hook",
        "tier": "write",
        "mode": "write",
        "worktreeSource": "/home/u/ws/primary-repo",
        "sourceRepo": "/home/u/ws/secondary-repo",
        "repo": "/home/u/ws/tertiary-repo",
    });
    let write = extract_running_agy_meta(&write_meta, Some("author".to_string()));
    assert_eq!(write.role.as_deref(), Some("author"));
    assert_eq!(write.tier.as_deref(), Some("write"));
    assert_eq!(write.mode.as_deref(), Some("write"));
    assert_eq!(write.repo.as_deref(), Some("primary-repo"));

    // 5. Nested `worktree.source` works and built-in `reviewer` role is preserved.
    let nested_wt_meta = json!({
        "name": "write-with-wt",
        "tier": "write",
        "mode": "write",
        "worktree": {"source": "/home/u/ws/wt-source-repo", "path": "/tmp/wt"},
    });
    let rev_round = extract_running_agy_meta(&nested_wt_meta, Some("reviewer".to_string()));
    assert_eq!(rev_round.role.as_deref(), Some("reviewer"));
    assert_eq!(rev_round.repo.as_deref(), Some("wt-source-repo"));
    assert_eq!(rev_round.tier.as_deref(), Some("write"));
    assert_eq!(rev_round.mode.as_deref(), Some("write"));

    // 6. JSON serialization emits optional repo/tier/mode when Some and omits them when None.
    let proc_with_meta = RunningAgy {
        pid: 4242,
        delegate_run: Some("20261130-230000-diff-audit".into()),
        run_name: review.run_name,
        role: review.role,
        round: None,
        repo: review.repo,
        tier: review.tier,
        mode: review.mode,
        account: Some("alpha".into()),
        is_overlay: true,
        started_epoch: Some(1_700_000_000),
        cmdline: "agy -p ...".into(),
    };
    let j = running_agy_to_json(&proc_with_meta);
    assert_eq!(j["role"], "review");
    assert_eq!(j["repo"], "norvane");
    assert_eq!(j["tier"], "review");
    assert_eq!(j["mode"], "read-only");

    let bare_proc = RunningAgy {
        pid: 4243,
        delegate_run: None,
        run_name: None,
        role: None,
        round: None,
        repo: None,
        tier: None,
        mode: None,
        account: None,
        is_overlay: false,
        started_epoch: None,
        cmdline: "agy".into(),
    };
    let j_bare = running_agy_to_json(&bare_proc);
    assert!(j_bare.get("repo").is_none());
    assert!(j_bare.get("tier").is_none());
    assert!(j_bare.get("mode").is_none());
}

#[test]
fn cred_overlay_apply_env_anchors_toolchain_and_xdg_data_to_real_home() {
    let base = TempHome::create().unwrap();
    let real_home = base.path.join("home");
    let real_cfg = real_home.join(".config");
    let root = real_cfg.join("delegate/agy-accounts");
    fs::create_dir_all(real_home.join(".gemini/antigravity-cli")).unwrap();

    let alpha_slot = slot_dir(&root, "alpha");
    ensure_dir_mode(&alpha_slot, 0o700).unwrap();
    let alpha_v1 = make_test_token_json("alpha@example.test", "ALPHA-V1", "2026-11-25T10:00:00Z");
    write_secret_0600(&alpha_slot.join("antigravity-cli-oauth-token"), &alpha_v1, true).unwrap();
    install_slot_to_home(&alpha_slot, &real_home).unwrap();
    save_state(
        &root,
        &json!({
            "schemaVersion": SCHEMA_VERSION,
            "active": "alpha",
            "accounts": {
                "alpha": {"id": "alpha", "email": "alpha@example.test"}
            }
        }),
    )
    .unwrap();

    let (_, overlay_opt) =
        AgyCredOverlay::prepare_active_for(&root, &real_home, &real_cfg).unwrap();
    let overlay = overlay_opt.expect("overlay should be created");
    let ov_path = overlay.overlay_home().to_path_buf();
    assert_ne!(ov_path, real_home);

    let collect_envs = |cmd: &Command| -> BTreeMap<String, Option<PathBuf>> {
        cmd.get_envs()
            .map(|(k, v)| (k.to_string_lossy().into_owned(), v.map(PathBuf::from)))
            .collect()
    };

    // 1. When parent env is unset or empty, toolchain & non-credential XDG paths anchor to real_home.
    let mut cmd_unset = Command::new("true");
    overlay.apply_env_with(&mut cmd_unset, |k| {
        if k == "CARGO_HOME" {
            Some(std::ffi::OsString::new())
        } else {
            None
        }
    });
    let envs_unset = collect_envs(&cmd_unset);
    assert_eq!(envs_unset.get("HOME").and_then(Option::as_deref), Some(ov_path.as_path()));
    assert_eq!(
        envs_unset.get("XDG_CONFIG_HOME").and_then(Option::as_deref),
        Some(ov_path.join(".config").as_path())
    );
    for (key, rel) in [
        ("RUSTUP_HOME", ".rustup"),
        ("CARGO_HOME", ".cargo"),
        ("XDG_DATA_HOME", ".local/share"),
        ("XDG_STATE_HOME", ".local/state"),
        ("XDG_CACHE_HOME", ".cache"),
    ] {
        let val = envs_unset
            .get(key)
            .and_then(Option::as_deref)
            .unwrap_or_else(|| panic!("{key} should be set when parent env is unset/empty"));
        assert_eq!(val, real_home.join(rel).as_path(), "{key} must point to real_home/{rel}");
        assert!(
            !val.starts_with(&ov_path),
            "{key} ({}) must not point inside temporary overlay HOME ({})",
            val.display(),
            ov_path.display()
        );
    }

    // 2. When parent env already sets these variables, apply_env preserves parent values.
    let mut cmd_preset = Command::new("true");
    overlay.apply_env_with(&mut cmd_preset, |k| {
        Some(std::ffi::OsString::from(format!("/custom/{k}")))
    });
    let envs_preset = collect_envs(&cmd_preset);
    assert_eq!(envs_preset.get("HOME").and_then(Option::as_deref), Some(ov_path.as_path()));
    assert_eq!(
        envs_preset.get("XDG_CONFIG_HOME").and_then(Option::as_deref),
        Some(ov_path.join(".config").as_path())
    );
    for key in [
        "RUSTUP_HOME",
        "CARGO_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "XDG_CACHE_HOME",
    ] {
        assert!(
            !envs_preset.contains_key(key),
            "{key} should not be overridden when already set in parent env"
        );
    }

    // 3. Real apply_env delegates consistently against the live process environment.
    let mut cmd_live = Command::new("true");
    overlay.apply_env(&mut cmd_live);
    let envs_live = collect_envs(&cmd_live);
    assert_eq!(envs_live.get("HOME").and_then(Option::as_deref), Some(ov_path.as_path()));
    assert_eq!(
        envs_live.get("XDG_CONFIG_HOME").and_then(Option::as_deref),
        Some(ov_path.join(".config").as_path())
    );
    for (key, rel) in [
        ("RUSTUP_HOME", ".rustup"),
        ("CARGO_HOME", ".cargo"),
        ("XDG_DATA_HOME", ".local/share"),
    ] {
        if env::var_os(key).is_none_or(|v| v.is_empty()) {
            let val = envs_live
                .get(key)
                .and_then(Option::as_deref)
                .unwrap_or_else(|| panic!("{key} should be set by apply_env"));
            assert_eq!(val, real_home.join(rel).as_path());
            assert!(!val.starts_with(&ov_path));
        } else {
            assert!(!envs_live.contains_key(key));
        }
    }
}

#[test]
fn live_email_prioritizes_antigravity_cli_token_over_stale_google_accounts() {
    let base = TempHome::create().unwrap();
    let h = &base.path;
    fs::create_dir_all(h.join(".gemini/antigravity-cli")).unwrap();
    fs::write(
        h.join(".gemini/google_accounts.json"),
        r#"{"active":"orbit@example.test","old":[]}"#,
    )
    .unwrap();
    // Before cli token exists, falls back to google_accounts.json.
    assert_eq!(live_email(h).as_deref(), Some("orbit@example.test"));

    // When a long-lived agy process overwrites antigravity-cli/antigravity-oauth-token
    // with another account without touching google_accounts.json, live_email must report it.
    fs::write(
        h.join(".gemini/antigravity-cli/antigravity-oauth-token"),
        make_test_token_json("nova@example.test", "AT-G", "2026-11-25T19:50:07Z"),
    )
    .unwrap();
    assert_eq!(live_email(h).as_deref(), Some("nova@example.test"));
    let all = collect_home_cred_emails(h);
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].1, "nova@example.test");
    assert_eq!(all[1].1, "orbit@example.test");
}

#[test]
fn verify_slot_identity_checks_creds_output_and_agy_logs() {
    let out = "\
Account: beta@example.test
Gemini Models\tWeekly Limit Remaining\t50%\t2026-11-30T20:09:03Z
Post \"https://daily-cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary\"
";
    let out_emails = extract_identity_emails_from_output(out);
    assert_eq!(out_emails, vec!["beta@example.test".to_string()]);

    let base = TempHome::create().unwrap();
    let log_dir = base.path.join(".gemini/antigravity-cli/log");
    fs::create_dir_all(&log_dir).unwrap();
    fs::write(
        log_dir.join("cli-test.log"),
        "I1125 19:02:06 server_oauth.go:221] applyAuthResult: email=beta@example.test, authMethod=consumer\n\
         I1125 19:02:06 server_oauth.go:226] OAuth: authenticated successfully as beta@example.test\n",
    )
    .unwrap();
    let log_emails = extract_identity_emails_from_agy_logs(&base.path);
    assert_eq!(log_emails, vec!["beta@example.test".to_string()]);

    let alpha_creds = vec![(
        ".gemini/antigravity-cli/antigravity-oauth-token",
        "alpha@example.test".to_string(),
    )];
    assert!(verify_slot_identity("alpha@example.test", &alpha_creds, &[], &[]).is_ok());
    // Output or log reporting beta when target is alpha must fail with observed = beta.
    assert_eq!(
        verify_slot_identity("alpha@example.test", &alpha_creds, &out_emails, &[]),
        Err("beta@example.test".to_string())
    );
    assert_eq!(
        verify_slot_identity("alpha@example.test", &alpha_creds, &[], &log_emails),
        Err("beta@example.test".to_string())
    );
    // Zero observed identities when target email is known must fail closed.
    assert_eq!(
        verify_slot_identity("alpha@example.test", &[], &[], &[]),
        Err(String::new())
    );
}

#[test]
fn find_duplicate_quota_slot_groups_requires_exact_match_including_reset_at() {
    let same_entries = json!([
        {"pool":"Gemini Models","window":"weekly","windowLabel":"Weekly Limit Remaining","remainingPct":50.0,"resetAt":"2026-11-30T20:09:03Z"},
        {"pool":"Claude and GPT models","window":"weekly","windowLabel":"Weekly Limit Remaining","remainingPct":90.0,"resetAt":"2026-11-27T02:47:42Z"}
    ]);
    let diff_reset = json!([
        {"pool":"Gemini Models","window":"weekly","windowLabel":"Weekly Limit Remaining","remainingPct":50.0,"resetAt":"2026-11-30T20:03:02Z"},
        {"pool":"Claude and GPT models","window":"weekly","windowLabel":"Weekly Limit Remaining","remainingPct":90.0,"resetAt":"2026-11-27T02:47:42Z"}
    ]);

    let dup_accounts = vec![
        json!({"id":"nova","quota":{"ok":true,"entries":same_entries}}),
        json!({"id":"orbit","quota":{"ok":true,"entries":same_entries}}),
    ];
    assert_eq!(
        find_duplicate_quota_slot_groups(&dup_accounts),
        vec![vec!["nova".to_string(), "orbit".to_string()]]
    );

    // Same percentages but different resetAt must NOT trigger duplicate warning.
    let distinct_accounts = vec![
        json!({"id":"nova","quota":{"ok":true,"entries":same_entries}}),
        json!({"id":"orbit","quota":{"ok":true,"entries":diff_reset}}),
    ];
    assert!(find_duplicate_quota_slot_groups(&distinct_accounts).is_empty());

    // Empty entries must NOT trigger duplicate warning.
    let empty_accounts = vec![
        json!({"id":"nova","quota":{"ok":false,"entries":[]}}),
        json!({"id":"orbit","quota":{"ok":false,"entries":[]}}),
    ];
    assert!(find_duplicate_quota_slot_groups(&empty_accounts).is_empty());
}

#[test]
fn detect_quota_depletion_warnings_flags_only_when_earlier_than_reset() {
    let snap = json!({
        "mode": "fixed",
        "active": "hot-acct",
        "accounts": [
            {
                "id": "standby-hot",
                "active": false,
                "quota": {
                    "ok": true,
                    "entries": [
                        {"pool": "Gemini Models", "window": "weekly", "remainingPct": 25.0, "resetInSeconds": 432000}
                    ]
                },
                "quotaEstimate": {
                    "pools": [{
                        "pool": "Gemini Models",
                        "tier": "yellow",
                        "weekly": {
                            "pool": "Gemini Models",
                            "status": "depletes",
                            "alert": true,
                            "fastMinutes": 300,
                            "midMinutes": 360,
                            "slowMinutes": 420,
                            "runningCount": 1,
                            "basis": "24h"
                        }
                    }]
                }
            },
            {
                "id": "hot-acct",
                "active": true,
                "quota": {
                    "ok": true,
                    "entries": [
                        {"pool": "Gemini Models", "window": "weekly", "remainingPct": 35.0, "resetInSeconds": 432000}
                    ]
                },
                "quotaEstimate": {
                    "pools": [{
                        "pool": "Gemini Models",
                        "tier": "yellow",
                        "weekly": {
                            "pool": "Gemini Models",
                            "status": "depletes",
                            "alert": true,
                            "fastMinutes": 600,
                            "midMinutes": 660,
                            "slowMinutes": 720,
                            "runningCount": 1,
                            "basis": "24h"
                        }
                    }]
                }
            }
        ]
    });
    // Fixed mode alerts ONLY on active `hot-acct`, never on inactive `standby-hot`.
    let warns = detect_quota_depletion_warnings(&snap);
    assert_eq!(warns.len(), 1);
    assert_eq!(warns[0].account_id, "hot-acct");
    assert!(warns[0].active);
    assert_eq!(warns[0].pool, "Gemini");
    let line = format_status_quota_warning_line(&warns).expect("warning line");
    assert!(line.contains("⚠ 额度预警"), "{line}");
    assert!(line.contains("hot-acct"), "{line}");
    assert!(line.contains("11 小时"), "{line}");
    assert!(!line.contains("不自动换号"), "{line}");

    // Auto mode with a Green backup slot suppresses warning.
    let auto_green_backup = json!({
        "mode": "auto",
        "autoSwitch": {
            "enabled": true,
            "poolSummary": { "gemini": { "selected": "slot-a" } }
        },
        "accounts": [
            {
                "id": "slot-a",
                "active": true,
                "quota": {
                    "ok": true,
                    "entries": [
                        {"pool": "Gemini Models", "window": "fiveHour", "remainingPct": 25.0, "resetInSeconds": 10800}
                    ]
                },
                "quotaEstimate": {
                    "pools": [{
                        "pool": "Gemini Models",
                        "tier": "yellow",
                        "fiveHour": {
                            "pool": "Gemini Models",
                            "status": "depletes",
                            "alert": true,
                            "fastMinutes": 35,
                            "midMinutes": 45,
                            "slowMinutes": 60,
                            "runningCount": 1,
                            "basis": "30m"
                        }
                    }]
                }
            },
            {
                "id": "slot-b",
                "active": false,
                "quota": {
                    "ok": true,
                    "entries": [
                        {"pool": "Gemini Models", "window": "fiveHour", "remainingPct": 95.0, "resetInSeconds": 14400}
                    ]
                },
                "quotaEstimate": {
                    "pools": [{
                        "pool": "Gemini Models",
                        "tier": "green",
                        "fiveHour": { "pool": "Gemini Models", "status": "idle" }
                    }]
                }
            }
        ]
    });
    assert!(
        detect_quota_depletion_warnings(&auto_green_backup).is_empty(),
        "auto mode with green backup must suppress depletion alert"
    );

    // Auto mode when ALL slots are non-Green and combined capacity won't reach earliest reset -> warns.
    let mut auto_all_low = auto_green_backup.clone();
    auto_all_low["accounts"][1]["quota"]["entries"][0]["remainingPct"] = json!(5.0);
    auto_all_low["accounts"][1]["quotaEstimate"]["pools"][0]["tier"] = json!("red");
    let auto_warns = detect_quota_depletion_warnings(&auto_all_low);
    assert_eq!(auto_warns.len(), 1);
    assert!(auto_warns[0].auto_all_low);
    let auto_line = format_status_quota_warning_line(&auto_warns).expect("auto warning line");
    assert!(auto_line.contains("auto 模式 Gemini 池"), "{auto_line}");
    assert!(auto_line.contains("slot-a 5h 25%"), "{auto_line}");
    assert!(auto_line.contains("slot-b 5h 5%"), "{auto_line}");

    // Backup with passive_error synthetic 15m reset must NOT suppress auto all-low warning.
    let mut auto_passive_backup = auto_all_low.clone();
    auto_passive_backup["accounts"][1]["quota"]["entries"][0]["remainingPct"] = json!(0.0);
    auto_passive_backup["accounts"][1]["quota"]["entries"][0]["resetInSeconds"] = json!(900);
    auto_passive_backup["accounts"][1]["quota"]["entries"][0]["source"] = json!("passive_error");
    let passive_warns = detect_quota_depletion_warnings(&auto_passive_backup);
    assert_eq!(
        passive_warns.len(),
        1,
        "passive_error synthetic 15m reset on backup must not suppress auto all-low alert"
    );

    // Backup whose weekly is 0% (Red) must NOT contribute its 5h % to combined capacity
    // nor suppress auto 5h warning even if its 5h is high (60%) or resets soon.
    let mut auto_weekly_blocked = auto_all_low.clone();
    auto_weekly_blocked["accounts"][1]["quota"]["entries"] = json!([
        {"pool": "Gemini Models", "window": "fiveHour", "remainingPct": 60.0, "resetInSeconds": 1200},
        {"pool": "Gemini Models", "window": "weekly", "remainingPct": 0.0, "resetInSeconds": 200000}
    ]);
    let wb_warns = detect_quota_depletion_warnings(&auto_weekly_blocked);
    assert_eq!(
        wb_warns.len(),
        1,
        "backup with 0% weekly must not suppress auto 5h alert even if 5h is 60% and resets soon"
    );
    assert_eq!(
        wb_warns[0].remaining_minutes, 45,
        "weekly-blocked backup's 5h % must not inflate combined_pct"
    );

    // Tiny reset window (< 5m) must never round ETA above resetAt.
    assert_eq!(format_eta_zh_phrase(2, 2, Some(2), 240), "约 3 分钟后用完");
    assert_eq!(format_eta_zh_phrase(2, 2, Some(3), 240), "约 3 分钟后到重置前之间用完");
    assert_eq!(format_eta_zh_phrase(1, 1, None, 90), "即将用完");
}

#[test]
fn sticky_session_keeps_pinned_slot_and_only_falls_back_to_active_when_unavailable() {
    let base = TempHome::create().unwrap();
    let real_home = base.path.join("home");
    let real_cfg = real_home.join(".config");
    let root = real_cfg.join("delegate/agy-accounts");
    fs::create_dir_all(real_home.join(".gemini/antigravity-cli")).unwrap();

    for (id, email, tok) in [
        ("alpha", "alpha@example.test", "ALPHA-V1"),
        ("beta", "beta@example.test", "BETA-V1"),
        ("gamma", "gamma@example.test", "GAMMA-V1"),
    ] {
        let sdir = slot_dir(&root, id);
        ensure_dir_mode(&sdir, 0o700).unwrap();
        let bytes = make_test_token_json(email, tok, "2026-11-26T20:00:00Z");
        write_secret_0600(&sdir.join("antigravity-cli-oauth-token"), &bytes, true).unwrap();
    }
    // Live ~/.gemini holds beta (current active).
    install_slot_to_home(&slot_dir(&root, "beta"), &real_home).unwrap();
    save_state(
        &root,
        &json!({
            "schemaVersion": SCHEMA_VERSION,
            "active": "beta",
            "accounts": {
                "alpha": {"id": "alpha", "email": "alpha@example.test"},
                "beta": {"id": "beta", "email": "beta@example.test"},
                "gamma": {"id": "gamma", "email": "gamma@example.test"}
            }
        }),
    )
    .unwrap();

    let now_ep = iso_epoch("2026-11-26T16:00:00Z").unwrap();
    let empty_quota = json!({"accounts": {}});

    // 1. Pinned alpha stays on alpha even though active is beta; refresh writes back to alpha only.
    let prep = AgyCredOverlay::prepare_for_session_in(
        &root,
        &real_home,
        &real_cfg,
        Some("alpha"),
        "agy/gemini-4-neon",
        &empty_quota,
        now_ep,
    )
    .unwrap();
    assert_eq!(prep.account_id.as_deref(), Some("alpha"));
    assert!(prep.switched.is_none());
    let mut ov = prep.overlay.expect("overlay for alpha");
    let refreshed_alpha =
        make_test_token_json("alpha@example.test", "ALPHA-V2", "2026-11-26T22:00:00Z");
    write_secret_0600(
        &ov.overlay_home()
            .join(".gemini/antigravity-cli/antigravity-oauth-token"),
        &refreshed_alpha,
        false,
    )
    .unwrap();
    assert_eq!(ov.finish(), 1);
    let alpha_slot_doc: Value = serde_json::from_slice(
        &fs::read(slot_dir(&root, "alpha").join("antigravity-cli-oauth-token")).unwrap(),
    )
    .unwrap();
    assert_eq!(alpha_slot_doc["token"]["access_token"], "ALPHA-V2");
    let live_doc: Value = serde_json::from_slice(
        &fs::read(real_home.join(".gemini/antigravity-cli/antigravity-oauth-token")).unwrap(),
    )
    .unwrap();
    assert_eq!(live_doc["token"]["access_token"], "BETA-V1");

    // 2. Fresh session (pinned = None) uses active beta.
    let fresh = AgyCredOverlay::prepare_for_session_in(
        &root,
        &real_home,
        &real_cfg,
        None,
        "agy/gemini-4-neon",
        &empty_quota,
        now_ep,
    )
    .unwrap();
    assert_eq!(fresh.account_id.as_deref(), Some("beta"));
    assert!(fresh.switched.is_none());

    // 3. Cached quota 0% on Gemini pool MUST stay strictly sticky on pinned alpha
    //    (never silently switch accounts while resuming an existing conversation).
    let exhausted_quota = json!({
        "accounts": {
            "alpha": {
                "ok": true,
                "fetchedEpoch": now_ep,
                "entries": [
                    {"pool": "Gemini Models", "window": "fiveHour", "remainingPct": 0.0, "resetAt": "2026-11-26T18:00:00Z"},
                    {"pool": "Claude and GPT models", "window": "fiveHour", "remainingPct": 85.0, "resetAt": "2026-11-26T18:00:00Z"}
                ]
            }
        }
    });
    let keep_sticky_on_zero = AgyCredOverlay::prepare_for_session_in(
        &root,
        &real_home,
        &real_cfg,
        Some("alpha"),
        "agy/gemini-4-neon",
        &exhausted_quota,
        now_ep,
    )
    .unwrap();
    assert_eq!(keep_sticky_on_zero.account_id.as_deref(), Some("alpha"));
    assert!(keep_sticky_on_zero.switched.is_none());

    // 4. Same quota cache, but Claude model -> Claude pool is 85%, so stays on alpha.
    let keep_claude = AgyCredOverlay::prepare_for_session_in(
        &root,
        &real_home,
        &real_cfg,
        Some("alpha"),
        "agy/claude-opus-4-6",
        &exhausted_quota,
        now_ep,
    )
    .unwrap();
    assert_eq!(keep_claude.account_id.as_deref(), Some("alpha"));
    assert!(keep_claude.switched.is_none());

    // 5. Past resetAt -> stale 0% is ignored, stays on alpha.
    let past_reset_quota = json!({
        "accounts": {
            "alpha": {
                "ok": true,
                "entries": [
                    {"pool": "Gemini Models", "window": "fiveHour", "remainingPct": 0.0, "resetAt": "2026-11-26T15:00:00Z"}
                ]
            }
        }
    });
    let keep_past = AgyCredOverlay::prepare_for_session_in(
        &root,
        &real_home,
        &real_cfg,
        Some("alpha"),
        "agy/gemini-4-neon",
        &past_reset_quota,
        now_ep,
    )
    .unwrap();
    assert_eq!(keep_past.account_id.as_deref(), Some("alpha"));
    assert!(keep_past.switched.is_none());

    // 6. Active is STILL alpha while alpha is exhausted -> NEVER auto-rotates to beta or gamma.
    save_state(
        &root,
        &json!({
            "schemaVersion": SCHEMA_VERSION,
            "active": "alpha",
            "accounts": {
                "alpha": {"id": "alpha", "email": "alpha@example.test"},
                "beta": {"id": "beta", "email": "beta@example.test"},
                "gamma": {"id": "gamma", "email": "gamma@example.test"}
            }
        }),
    )
    .unwrap();
    let no_auto_rotate = AgyCredOverlay::prepare_for_session_in(
        &root,
        &real_home,
        &real_cfg,
        Some("alpha"),
        "agy/gemini-4-neon",
        &exhausted_quota,
        now_ep,
    )
    .unwrap();
    assert_eq!(no_auto_rotate.account_id.as_deref(), Some("alpha"));
    assert!(no_auto_rotate.switched.is_none());

    // 7. Deleted pinned slot while active is beta -> falls back to active beta, never gamma.
    save_state(
        &root,
        &json!({
            "schemaVersion": SCHEMA_VERSION,
            "active": "beta",
            "accounts": {
                "beta": {"id": "beta", "email": "beta@example.test"},
                "gamma": {"id": "gamma", "email": "gamma@example.test"}
            }
        }),
    )
    .unwrap();
    let _ = fs::remove_dir_all(slot_dir(&root, "alpha"));
    let fb_deleted = AgyCredOverlay::prepare_for_session_in(
        &root,
        &real_home,
        &real_cfg,
        Some("alpha"),
        "agy/gemini-4-neon",
        &empty_quota,
        now_ep,
    )
    .unwrap();
    assert_eq!(fb_deleted.account_id.as_deref(), Some("beta"));
    let sw_del = fb_deleted.switched.expect("switch on deleted slot");
    assert_eq!(sw_del.from, "alpha");
    assert_eq!(sw_del.to, "beta");
    assert_eq!(sw_del.reason, "原槽位已删除");
}

fn setup_two_test_slots() -> (TempHome, PathBuf, PathBuf, PathBuf, Value) {
    let base = TempHome::create().unwrap();
    let real_home = base.path.join("home");
    let real_cfg = real_home.join(".config");
    let root = real_cfg.join("delegate/agy-accounts");
    fs::create_dir_all(real_home.join(".gemini/antigravity-cli")).unwrap();
    for (id, email, tok) in [
        ("acct-a", "a@example.test", "TOK-A"),
        ("acct-b", "b@example.test", "TOK-B"),
    ] {
        let sdir = slot_dir(&root, id);
        ensure_dir_mode(&sdir, 0o700).unwrap();
        let bytes = make_test_token_json(email, tok, "2026-11-27T20:00:00Z");
        write_secret_0600(&sdir.join("antigravity-cli-oauth-token"), &bytes, true).unwrap();
    }
    install_slot_to_home(&slot_dir(&root, "acct-a"), &real_home).unwrap();
    let state = json!({
        "schemaVersion": SCHEMA_VERSION,
        "active": "acct-a",
        "mode": "auto",
        "accounts": {
            "acct-a": {"id": "acct-a", "email": "a@example.test"},
            "acct-b": {"id": "acct-b", "email": "b@example.test"}
        }
    });
    save_state(&root, &state).unwrap();
    (base, root, real_home, real_cfg, state)
}

fn mk_pool_quota(
    now_ep: i64,
    a_gem: (f64, f64),
    b_gem: (f64, f64),
    reset_at: &str,
) -> Value {
    json!({
        "schemaVersion": 1,
        "updatedEpoch": now_ep,
        "updatedAt": format_epoch(now_ep, false, "%Y-%m-%dT%H:%M:%SZ"),
        "accounts": {
            "acct-a": {
                "ok": true,
                "fetchedEpoch": now_ep,
                "fetchedAt": format_epoch(now_ep, false, "%Y-%m-%dT%H:%M:%SZ"),
                "entries": [
                    {"pool": "Gemini Models", "window": "fiveHour", "remainingPct": a_gem.0, "resetAt": reset_at},
                    {"pool": "Gemini Models", "window": "weekly", "remainingPct": a_gem.1, "resetAt": "2026-12-04T00:00:00Z"}
                ]
            },
            "acct-b": {
                "ok": true,
                "fetchedEpoch": now_ep,
                "fetchedAt": format_epoch(now_ep, false, "%Y-%m-%dT%H:%M:%SZ"),
                "entries": [
                    {"pool": "Gemini Models", "window": "fiveHour", "remainingPct": b_gem.0, "resetAt": reset_at},
                    {"pool": "Gemini Models", "window": "weekly", "remainingPct": b_gem.1, "resetAt": "2026-12-04T00:00:00Z"}
                ]
            }
        }
    })
}

fn enabled_cfg() -> AgyAutoSwitchConfig {
    AgyAutoSwitchConfig::default()
}

#[test]
fn carbon_counterexample_double_low_no_ping_pong() {
    let (_base, root, _, _, state) = setup_two_test_slots();
    let now_ep = iso_epoch("2026-11-27T10:00:00Z").unwrap();
    let cfg = enabled_cfg();
    let mut pc = BTreeMap::new();
    pc.insert(QuotaPool::Gemini, "acct-a".to_string());
    let rw = BTreeMap::new();

    // Weekend double-low: both Yellow (5h=80%, 7d=25% vs 26%) -> stays on current acct-a.
    let q1 = mk_pool_quota(now_ep, (80.0, 25.0), (80.0, 26.0), "2026-11-27T15:00:00Z");
    let d1 = select_account_for_new_session(&root, &state, &q1, &pc, &rw, "agy/gemini-4-neon", &cfg, now_ep);
    assert_eq!(d1.selected_id.as_deref(), Some("acct-a"));
    assert!(!d1.pointer_changed);
    assert!(d1.switched.is_none());

    // 15m later: acct-a drops 2% to 23% (still Yellow) -> still stays on acct-a, no ping-pong.
    let q2 = mk_pool_quota(now_ep + 900, (78.0, 23.0), (80.0, 26.0), "2026-11-27T15:00:00Z");
    let d2 = select_account_for_new_session(&root, &state, &q2, &pc, &rw, "agy/gemini-4-neon", &cfg, now_ep + 900);
    assert_eq!(d2.selected_id.as_deref(), Some("acct-a"));
    assert!(!d2.pointer_changed);
}

#[test]
fn carbon_counterexample_never_switches_to_zero_pct_dead_slot_and_double_red_rule() {
    let (_base, root, _, _, state) = setup_two_test_slots();
    let now_ep = iso_epoch("2026-11-27T10:00:00Z").unwrap();
    let cfg = enabled_cfg();
    let mut pc = BTreeMap::new();
    pc.insert(QuotaPool::Gemini, "acct-a".to_string());
    let rw = BTreeMap::new();

    // A(5h=25%, 7d=60%) is Yellow; B(5h=0%, 7d=75%) is Red -> MUST stay on A, never switch to 0% B!
    let q = mk_pool_quota(now_ep, (25.0, 60.0), (0.0, 75.0), "2026-11-27T15:00:00Z");
    let d = select_account_for_new_session(&root, &state, &q, &pc, &rw, "agy/gemini-4-neon", &cfg, now_ep);
    assert_eq!(d.selected_id.as_deref(), Some("acct-a"));
    assert!(!d.pointer_changed);

    // Double-Red: A(5h=0%, 7d=80%) vs B(5h=3%, 7d=10%) -> B has 5h > 0, so switches to B.
    let q_red = mk_pool_quota(now_ep, (0.0, 80.0), (3.0, 10.0), "2026-11-27T15:00:00Z");
    let d_red = select_account_for_new_session(&root, &state, &q_red, &pc, &rw, "agy/gemini-4-neon", &cfg, now_ep);
    assert_eq!(d_red.selected_id.as_deref(), Some("acct-b"));
    assert!(d_red.pointer_changed);
    assert_eq!(d_red.switched.as_ref().unwrap().kind, "auto");

    // Double-Red both 5h=0%: A(0%, 50%) vs B(0%, 80%) -> both (false, 0) -> stays on current A.
    let q_both0 = mk_pool_quota(now_ep, (0.0, 50.0), (0.0, 80.0), "2026-11-27T15:00:00Z");
    let d_both0 = select_account_for_new_session(&root, &state, &q_both0, &pc, &rw, "agy/gemini-4-neon", &cfg, now_ep);
    assert_eq!(d_both0.selected_id.as_deref(), Some("acct-a"));
    assert!(!d_both0.pointer_changed);
}

#[test]
fn carbon_counterexample_7d_5h_mismatch_stays_on_current() {
    let (_base, root, _, _, state) = setup_two_test_slots();
    let now_ep = iso_epoch("2026-11-27T10:00:00Z").unwrap();
    let cfg = enabled_cfg();
    let mut pc = BTreeMap::new();
    pc.insert(QuotaPool::Gemini, "acct-a".to_string());
    let rw = BTreeMap::new();

    // A(5h=90%, 7d=29%) Yellow vs B(5h=12%, 7d=31%) Yellow -> stays on A!
    let q = mk_pool_quota(now_ep, (90.0, 29.0), (12.0, 31.0), "2026-11-27T15:00:00Z");
    let d = select_account_for_new_session(&root, &state, &q, &pc, &rw, "agy/gemini-4-neon", &cfg, now_ep);
    assert_eq!(d.selected_id.as_deref(), Some("acct-a"));
    assert!(!d.pointer_changed);
}

#[test]
fn carbon_counterexample_manual_use_syncs_all_pool_pointers() {
    let (base, root, _, _, state) = setup_two_test_slots();
    let state_root = base.path.join("state");
    fs::create_dir_all(&state_root).unwrap();
    let now_ep = iso_epoch("2026-11-27T10:00:00Z").unwrap();
    let cfg = enabled_cfg();

    // Initially Gemini pointer is acct-a, Claude pointer is acct-a.
    set_all_pool_currents_in(&state_root, "acct-a").unwrap();
    assert_eq!(load_pool_current_in(&state_root).get(&QuotaPool::Gemini).map(String::as_str), Some("acct-a"));
    assert_eq!(load_pool_current_in(&state_root).get(&QuotaPool::ClaudeGpt).map(String::as_str), Some("acct-a"));

    // Manual `use acct-b` syncs BOTH pools to acct-b.
    set_all_pool_currents_in(&state_root, "acct-b").unwrap();
    let pc = load_pool_current_in(&state_root);
    assert_eq!(pc.get(&QuotaPool::Gemini).map(String::as_str), Some("acct-b"));
    assert_eq!(pc.get(&QuotaPool::ClaudeGpt).map(String::as_str), Some("acct-b"));

    // Both Green -> next new session stays on acct-b (respecting manual `use acct-b`).
    let q = mk_pool_quota(now_ep, (80.0, 80.0), (80.0, 80.0), "2026-11-27T15:00:00Z");
    let d = select_account_for_new_session(&root, &state, &q, &pc, &BTreeMap::new(), "agy/gemini-4-neon", &cfg, now_ep);
    assert_eq!(d.selected_id.as_deref(), Some("acct-b"));
    assert!(!d.pointer_changed);
}

#[test]
fn carbon_counterexample_concurrent_blind_window_virtual_reserve() {
    let (_base, root, _, _, state) = setup_two_test_slots();
    let now_ep = iso_epoch("2026-11-27T10:00:00Z").unwrap();
    let cfg = enabled_cfg(); // perRunReservePct = 5.0
    let mut pc = BTreeMap::new();
    pc.insert(QuotaPool::Gemini, "acct-a".to_string());
    // Gap is 6% (< 15% hysteresis), so at equal concurrency (0 vs 0) acct-a stays put.
    let q = mk_pool_quota(now_ep, (34.0, 80.0), (40.0, 80.0), "2026-11-27T15:00:00Z");

    // k = 0 running writers -> eff_5h = 34 >= 30 (Green) -> stays on acct-a.
    let d0 = select_account_for_new_session(&root, &state, &q, &pc, &BTreeMap::new(), "agy/gemini-4-neon", &cfg, now_ep);
    assert_eq!(d0.selected_id.as_deref(), Some("acct-a"));
    assert!(!d0.pointer_changed);

    // k = 2 running Claude writers on acct-a -> does NOT deduct from Gemini's virtual reserve
    // (Gemini eff_5h stays 34.0 Green), while cross-pool running_total = 2 triggers Level 2
    // concurrency load balancing onto idle acct-b.
    let ev_gem_no_deduct = evaluate_slot_pool(&q["accounts"]["acct-a"], QuotaPool::Gemini, &cfg, 0, now_ep);
    assert_eq!(ev_gem_no_deduct.tier, QuotaTier::Green);
    assert_eq!(ev_gem_no_deduct.eff_five_hour_pct, Some(34.0));
    let mut rw_other_pool = BTreeMap::new();
    rw_other_pool.insert(("acct-a".to_string(), QuotaPool::ClaudeGpt), 2);
    let d_other = select_account_for_new_session(&root, &state, &q, &pc, &rw_other_pool, "agy/gemini-4-neon", &cfg, now_ep);
    assert_eq!(d_other.selected_id.as_deref(), Some("acct-b"));
    assert!(d_other.pointer_changed);
    assert!(d_other.reason.contains("并发负载均衡"), "reason={}", d_other.reason);

    // k = 2 running Gemini writers on acct-a -> eff_5h = 34 - 10 = 24 < 30 (Yellow) < B(Green)
    // -> triggers Level 1 tier upgrade to acct-b!
    let mut rw = BTreeMap::new();
    rw.insert(("acct-a".to_string(), QuotaPool::Gemini), 2);
    let d2 = select_account_for_new_session(&root, &state, &q, &pc, &rw, "agy/gemini-4-neon", &cfg, now_ep);
    assert_eq!(d2.selected_id.as_deref(), Some("acct-b"));
    assert!(d2.pointer_changed);
    assert!(d2.reason.contains("跨档切换"), "reason={}", d2.reason);
    assert_eq!(d2.switched.as_ref().unwrap().kind, "auto");
}

fn setup_three_test_slots() -> (TempHome, PathBuf, PathBuf, PathBuf, Value) {
    let base = TempHome::create().unwrap();
    let real_home = base.path.join("home");
    let real_cfg = real_home.join(".config");
    let root = real_cfg.join("delegate/agy-accounts");
    fs::create_dir_all(real_home.join(".gemini/antigravity-cli")).unwrap();
    for (id, email, tok) in [
        ("acct-a", "a@example.test", "TOK-A"),
        ("acct-b", "b@example.test", "TOK-B"),
        ("acct-c", "c@example.test", "TOK-C"),
    ] {
        let sdir = slot_dir(&root, id);
        ensure_dir_mode(&sdir, 0o700).unwrap();
        let bytes = make_test_token_json(email, tok, "2026-11-27T20:00:00Z");
        write_secret_0600(&sdir.join("antigravity-cli-oauth-token"), &bytes, true).unwrap();
    }
    install_slot_to_home(&slot_dir(&root, "acct-a"), &real_home).unwrap();
    let state = json!({
        "schemaVersion": SCHEMA_VERSION,
        "active": "acct-a",
        "mode": "auto",
        "accounts": {
            "acct-a": {"id": "acct-a", "email": "a@example.test"},
            "acct-b": {"id": "acct-b", "email": "b@example.test"},
            "acct-c": {"id": "acct-c", "email": "c@example.test"}
        }
    });
    save_state(&root, &state).unwrap();
    (base, root, real_home, real_cfg, state)
}

fn mk_three_pool_quota(
    now_ep: i64,
    a_gem: (f64, f64),
    b_gem: (f64, f64),
    c_gem: (f64, f64),
    reset_at: &str,
) -> Value {
    let mut q = mk_pool_quota(now_ep, a_gem, b_gem, reset_at);
    q["accounts"]["acct-c"] = json!({
        "ok": true,
        "fetchedEpoch": now_ep,
        "fetchedAt": format_epoch(now_ep, false, "%Y-%m-%dT%H:%M:%SZ"),
        "entries": [
            {"pool": "Gemini Models", "window": "fiveHour", "remainingPct": c_gem.0, "resetAt": reset_at},
            {"pool": "Gemini Models", "window": "weekly", "remainingPct": c_gem.1, "resetAt": "2026-12-04T00:00:00Z"}
        ]
    });
    q
}

#[test]
fn load_balance_three_green_accounts_spreads_six_concurrent_sessions_evenly() {
    let (_base, root, _, _, state) = setup_three_test_slots();
    let now_ep = iso_epoch("2026-11-27T10:00:00Z").unwrap();
    let cfg = enabled_cfg();
    let q = mk_three_pool_quota(
        now_ep,
        (100.0, 100.0),
        (100.0, 100.0),
        (100.0, 100.0),
        "2026-11-27T15:00:00Z",
    );

    let mut pc = BTreeMap::new();
    pc.insert(QuotaPool::Gemini, "acct-a".to_string());
    let mut running_writers: BTreeMap<(String, QuotaPool), usize> = BTreeMap::new();
    let mut running_totals: BTreeMap<String, usize> = BTreeMap::new();

    let expected_sorted_distributions = [
        vec![0, 0, 1],
        vec![0, 1, 1],
        vec![1, 1, 1],
        vec![1, 1, 2],
        vec![1, 2, 2],
        vec![2, 2, 2],
    ];

    for (step, want_dist) in expected_sorted_distributions.iter().enumerate() {
        let dec = select_account_for_new_session_with_totals_in(
            &root,
            &state,
            &q,
            &pc,
            &running_writers,
            &running_totals,
            "agy/gemini-4-neon",
            "",
            false,
            &cfg,
            now_ep,
        );
        let chosen = dec.selected_id.clone().expect("must pick an account");
        if dec.pointer_changed {
            pc.insert(QuotaPool::Gemini, chosen.clone());
            assert!(
                dec.reason.contains("并发负载均衡"),
                "step {step} switch reason should report concurrency load balancing: {}",
                dec.reason
            );
        }
        *running_writers.entry((chosen.clone(), QuotaPool::Gemini)).or_default() += 1;
        *running_totals.entry(chosen).or_default() += 1;

        let mut dist = vec![
            running_totals.get("acct-a").copied().unwrap_or(0),
            running_totals.get("acct-b").copied().unwrap_or(0),
            running_totals.get("acct-c").copied().unwrap_or(0),
        ];
        dist.sort();
        assert_eq!(&dist, want_dist, "step {step} distribution mismatch: {running_totals:?}");
    }
    assert_eq!(running_totals.get("acct-a"), Some(&2));
    assert_eq!(running_totals.get("acct-b"), Some(&2));
    assert_eq!(running_totals.get("acct-c"), Some(&2));
}

#[test]
fn load_balance_counts_scout_and_review_roles_across_all_pools() {
    let (base, root, _, _, state) = setup_three_test_slots();
    let now_ep = iso_epoch("2026-11-27T10:00:00Z").unwrap();
    let cfg = enabled_cfg();
    let q = mk_three_pool_quota(
        now_ep,
        (100.0, 100.0),
        (100.0, 100.0),
        (100.0, 100.0),
        "2026-11-27T15:00:00Z",
    );

    let runs_root = base.path.join("runs");
    let make_run = |name: &str, meta: Value, review_json: Option<Value>, marker: Option<&str>| {
        let dir = runs_root.join(name);
        fs::create_dir_all(&dir).unwrap();
        write_json(dir.join("meta.json"), &meta).unwrap();
        if let Some(rv) = review_json {
            write_json(dir.join("review.json"), &rv).unwrap();
        }
        if let Some(m) = marker {
            fs::write(dir.join(m), "").unwrap();
        }
        dir
    };

    // 1. Read-only scout on acct-a (Gemini pool) -> NOT a writer, MUST count in running_totals!
    let r_scout = make_run(
        "run-scout",
        json!({"model": "agy/gemini-4-neon", "mode": "read", "agyAccount": "acct-a"}),
        None,
        None,
    );
    // 2. Write run in reviewing phase: author was acct-a, active reviewer is acct-b -> MUST count acct-b, NOT acct-a!
    let r_reviewing = make_run(
        "run-reviewing",
        json!({"model": "agy/gemini-4-neon", "mode": "write", "agyAccount": "acct-a", "reviewAgyAccount": "acct-b"}),
        Some(json!({"status": "reviewing"})),
        None,
    );
    // 3. Unknown-pool agy read-only review on acct-a -> MUST count acct-a!
    let r_unknown = make_run(
        "run-unknown-pool",
        json!({"model": "agy/mystery-v1", "mode": "read", "agyAccount": "acct-a"}),
        None,
        None,
    );
    // 4. Waiting and scouting runs -> MUST be excluded.
    let r_waiting = make_run(
        "run-waiting",
        json!({"model": "agy/gemini-4-neon", "mode": "write", "agyAccount": "acct-c"}),
        None,
        Some(".waiting"),
    );
    let r_scouting = make_run(
        "run-scouting",
        json!({"model": "agy/gemini-4-neon", "mode": "write", "agyAccount": "acct-c"}),
        None,
        Some(".scouting"),
    );
    // 5. Non-agy pi run -> MUST be excluded.
    let r_pi = make_run(
        "run-pi",
        json!({"model": "openai-codex/gpt-5", "agent": "pi", "mode": "write", "agyAccount": "acct-c"}),
        None,
        None,
    );

    let all_runs = vec![r_scout.clone(), r_reviewing, r_unknown, r_waiting, r_scouting, r_pi];
    let totals = count_running_totals_in(&all_runs, None);
    assert_eq!(totals.get("acct-a"), Some(&2), "scout + unknown-pool agy on acct-a: {totals:?}");
    assert_eq!(totals.get("acct-b"), Some(&1), "active reviewer on acct-b: {totals:?}");
    assert_eq!(totals.get("acct-c"), None, "waiting/scouting/pi excluded: {totals:?}");

    // Excluding r_scout drops acct-a from 2 to 1.
    let totals_ex = count_running_totals_in(&all_runs, Some(&r_scout));
    assert_eq!(totals_ex.get("acct-a"), Some(&1));

    // Even with EMPTY running_writers (pure scout/review workload), selector spreads to idle acct-c!
    let mut pc = BTreeMap::new();
    pc.insert(QuotaPool::Gemini, "acct-a".to_string());
    let dec = select_account_for_new_session_with_totals_in(
        &root,
        &state,
        &q,
        &pc,
        &BTreeMap::new(),
        &totals,
        "agy/gemini-4-neon",
        "",
        false,
        &cfg,
        now_ep,
    );
    assert_eq!(dec.selected_id.as_deref(), Some("acct-c"));
    assert!(dec.pointer_changed);
    assert!(dec.reason.contains("并发负载均衡"), "reason={}", dec.reason);
}

#[test]
fn load_balance_same_concurrency_green_quota_hysteresis_15pct() {
    let (_base, root, _, _, state) = setup_three_test_slots();
    let now_ep = iso_epoch("2026-11-27T10:00:00Z").unwrap();
    let cfg = enabled_cfg();
    let mut pc = BTreeMap::new();
    pc.insert(QuotaPool::Gemini, "acct-a".to_string());

    // 1. Equal concurrency (0, 0, 0), 5h gap = 10% (< 15%) -> stays on acct-a (no ping-pong).
    let q_small_gap = mk_three_pool_quota(
        now_ep,
        (80.0, 80.0),
        (90.0, 95.0),
        (89.0, 99.0),
        "2026-11-27T15:00:00Z",
    );
    let d_stay = select_account_for_new_session_with_totals_in(
        &root,
        &state,
        &q_small_gap,
        &pc,
        &BTreeMap::new(),
        &BTreeMap::new(),
        "agy/gemini-4-neon",
        "",
        false,
        &cfg,
        now_ep,
    );
    assert_eq!(d_stay.selected_id.as_deref(), Some("acct-a"));
    assert!(!d_stay.pointer_changed);
    assert!(d_stay.switched.is_none());

    // 2. Equal concurrency (0, 0, 0), 5h gap = 23% (77% vs 100% >= 15%) -> switches to acct-c (highest 5h, then 7d).
    let q_big_gap = mk_three_pool_quota(
        now_ep,
        (77.0, 80.0),
        (100.0, 85.0),
        (100.0, 95.0),
        "2026-11-27T15:00:00Z",
    );
    let d_switch = select_account_for_new_session_with_totals_in(
        &root,
        &state,
        &q_big_gap,
        &pc,
        &BTreeMap::new(),
        &BTreeMap::new(),
        "agy/gemini-4-neon",
        "",
        false,
        &cfg,
        now_ep,
    );
    assert_eq!(d_switch.selected_id.as_deref(), Some("acct-c"));
    assert!(d_switch.pointer_changed);
    assert!(d_switch.reason.contains("额度均衡"), "reason={}", d_switch.reason);
    assert!(d_switch.reason.contains("23%"), "reason={}", d_switch.reason);

    // 3. Equal concurrency (1, 1, 2): acct-c has higher load (2 > 1) so must NOT be picked;
    //    acct-b has same load (1 == 1) and 95% >= 77% + 15% -> switches to acct-b.
    let mut totals = BTreeMap::new();
    totals.insert("acct-a".to_string(), 1);
    totals.insert("acct-b".to_string(), 1);
    totals.insert("acct-c".to_string(), 2);
    let q_tie_load = mk_three_pool_quota(
        now_ep,
        (77.0, 80.0),
        (95.0, 80.0),
        (100.0, 100.0),
        "2026-11-27T15:00:00Z",
    );
    let d_same_load = select_account_for_new_session_with_totals_in(
        &root,
        &state,
        &q_tie_load,
        &pc,
        &BTreeMap::new(),
        &totals,
        "agy/gemini-4-neon",
        "",
        false,
        &cfg,
        now_ep,
    );
    assert_eq!(d_same_load.selected_id.as_deref(), Some("acct-b"));
    assert!(d_same_load.pointer_changed);
    assert!(d_same_load.reason.contains("额度均衡"), "reason={}", d_same_load.reason);
}

#[test]
fn load_balance_never_downgrades_green_to_idle_yellow() {
    let (_base, root, _, _, state) = setup_three_test_slots();
    let now_ep = iso_epoch("2026-11-27T10:00:00Z").unwrap();
    let cfg = enabled_cfg();

    // acct-a is Green (80%/80%) with 3 running; acct-b & acct-c are Yellow (20%/80%) with 0 running.
    // MUST stay on Green acct-a; never downgrade to Yellow just to reduce concurrency!
    let q_one_green = mk_three_pool_quota(
        now_ep,
        (80.0, 80.0),
        (20.0, 80.0),
        (25.0, 90.0),
        "2026-11-27T15:00:00Z",
    );
    let mut pc = BTreeMap::new();
    pc.insert(QuotaPool::Gemini, "acct-a".to_string());
    let mut totals = BTreeMap::new();
    totals.insert("acct-a".to_string(), 3);
    let d_keep_green = select_account_for_new_session_with_totals_in(
        &root,
        &state,
        &q_one_green,
        &pc,
        &BTreeMap::new(),
        &totals,
        "agy/gemini-4-neon",
        "",
        false,
        &cfg,
        now_ep,
    );
    assert_eq!(d_keep_green.selected_id.as_deref(), Some("acct-a"));
    assert!(!d_keep_green.pointer_changed);
    assert!(d_keep_green.switched.is_none());

    // Reverse: acct-a is Yellow (20%/80%, running=0); acct-b is Green (90%/90%, running=2);
    // acct-c is Green (70%/70%, running=0). Level 1 upgrades to Green and picks lowest running (acct-c)!
    let q_two_green = mk_three_pool_quota(
        now_ep,
        (20.0, 80.0),
        (90.0, 90.0),
        (70.0, 70.0),
        "2026-11-27T15:00:00Z",
    );
    let mut totals_rev = BTreeMap::new();
    totals_rev.insert("acct-b".to_string(), 2);
    let d_upgrade = select_account_for_new_session_with_totals_in(
        &root,
        &state,
        &q_two_green,
        &pc,
        &BTreeMap::new(),
        &totals_rev,
        "agy/gemini-4-neon",
        "",
        false,
        &cfg,
        now_ep,
    );
    assert_eq!(d_upgrade.selected_id.as_deref(), Some("acct-c"));
    assert!(d_upgrade.pointer_changed);
    assert!(d_upgrade.reason.contains("跨档切换"), "reason={}", d_upgrade.reason);
}

#[test]
fn load_balance_sticky_pinned_and_fixed_mode_unaffected() {
    let (_base, root, real_home, real_cfg, mut state) = setup_two_test_slots();
    let now_ep = iso_epoch("2026-11-27T10:00:00Z").unwrap();
    let cfg = enabled_cfg();
    let q = mk_pool_quota(now_ep, (60.0, 80.0), (100.0, 100.0), "2026-11-27T15:00:00Z");

    let mut pc = BTreeMap::new();
    pc.insert(QuotaPool::Gemini, "acct-a".to_string());
    let mut totals = BTreeMap::new();
    totals.insert("acct-a".to_string(), 5);

    // 1. Pinned (`reply` / rework sticky) session in auto mode stays 100% on acct-a.
    {
        let _lock = acquire_accounts_lock(&root).unwrap();
        let (prep, ptr_upd) = AgyCredOverlay::prepare_for_session_locked(
            &root,
            &real_home,
            &real_cfg,
            Some("acct-a"),
            None,
            "agy/gemini-4-neon",
            "",
            true,
            &cfg,
            &q,
            &pc,
            &BTreeMap::new(),
            &totals,
            now_ep,
        )
        .unwrap();
        assert_eq!(prep.account_id.as_deref(), Some("acct-a"));
        assert!(prep.switched.is_none());
        assert!(ptr_upd.is_none());
    }

    // 2. Fixed mode (`use acct-a`) stays 100% on acct-a regardless of concurrency or quota gap.
    state["mode"] = json!("fixed");
    save_state(&root, &state).unwrap();
    let d_fixed = select_account_for_new_session_with_totals_in(
        &root,
        &state,
        &q,
        &pc,
        &BTreeMap::new(),
        &totals,
        "agy/gemini-4-neon",
        "",
        false,
        &cfg,
        now_ep,
    );
    assert_eq!(d_fixed.selected_id.as_deref(), Some("acct-a"));
    assert!(!d_fixed.pointer_changed);
    assert!(d_fixed.switched.is_none());
}

#[test]
fn load_balance_unknown_model_pool_prefers_lower_concurrency_without_mutating_pointer() {
    let (_base, root, _, _, state) = setup_three_test_slots();
    let now_ep = iso_epoch("2026-11-27T10:00:00Z").unwrap();
    let cfg = enabled_cfg();
    // acct-a & acct-c are non-0%; acct-b has a 0% entry.
    let q = mk_three_pool_quota(
        now_ep,
        (80.0, 80.0),
        (0.0, 80.0),
        (80.0, 80.0),
        "2026-11-27T15:00:00Z",
    );
    let mut totals = BTreeMap::new();
    totals.insert("acct-a".to_string(), 2);
    totals.insert("acct-c".to_string(), 1);
    let dec = select_account_for_new_session_with_totals_in(
        &root,
        &state,
        &q,
        &BTreeMap::new(),
        &BTreeMap::new(),
        &totals,
        "agy/mystery-v1",
        "",
        false,
        &cfg,
        now_ep,
    );
    // Must skip 0% acct-b and load-balance to lower-running non-0% acct-c without changing poolCurrent.
    assert_eq!(dec.selected_id.as_deref(), Some("acct-c"));
    assert!(!dec.pointer_changed);
    assert_eq!(dec.pool, None);
    assert!(dec.switched.is_some());
    assert!(dec.reason.contains("未知模型池并发负载均衡"), "reason={}", dec.reason);
    assert!(
        !dec.reason.contains("不改池指针"),
        "unknown-pool reason should avoid pointer jargon: {}",
        dec.reason
    );
}

#[test]
fn pick_header_and_snapshot_avoid_live_slot_jargon_and_expose_gap_pct() {
    let auto_hdr = format_pick_header_line(true, "auto（多号并发负载均衡）", "alpha", "2m前");
    assert!(
        auto_hdr.contains("委派回退槽：alpha（auto 委派独立均衡，不影响主控登录）"),
        "auto_hdr={auto_hdr}"
    );
    assert!(
        !auto_hdr.contains("实盘") && !auto_hdr.contains("手动 agy 默认号"),
        "auto_hdr={auto_hdr}"
    );

    let fixed_hdr = format_pick_header_line(false, "固定号（alpha）", "alpha", "2m前");
    assert!(fixed_hdr.contains("委派固定槽：alpha"), "fixed_hdr={fixed_hdr}");
    assert!(
        !fixed_hdr.contains("实盘") && !fixed_hdr.contains("手动默认号"),
        "fixed_hdr={fixed_hdr}"
    );

    let snap = snapshot_json_opts(RunningAgyScanMode::Skip, None);
    assert_eq!(
        snap["autoSwitch"]["loadBalanceFiveHourGapPct"].as_f64(),
        Some(LOAD_BALANCE_FIVE_HOUR_GAP_PCT)
    );
}

#[test]
fn carbon_counterexample_reset_at_60s_buffer_and_post_reset_unknown() {
    let (_base, root, _, _, state) = setup_two_test_slots();
    let reset_str = "2026-11-27T12:00:00Z";
    let reset_ep = iso_epoch(reset_str).unwrap();
    let cfg = enabled_cfg();

    // A was 0% at reset_ep - 600; B is measured 50%/60% (Green).
    let q = mk_pool_quota(reset_ep - 600, (0.0, 80.0), (50.0, 60.0), reset_str);

    // At reset_ep + 30 (within 60s buffer): A is STILL Red!
    let ev_buf = evaluate_slot_pool(&q["accounts"]["acct-a"], QuotaPool::Gemini, &cfg, 0, reset_ep + 30);
    assert_eq!(ev_buf.tier, QuotaTier::Red);
    assert_eq!(ev_buf.raw_five_hour_pct, Some(0.0));

    // At reset_ep + 60: A's 5h entry is reset -> treated as None (unknown, NOT 100.0%).
    let ev_after = evaluate_slot_pool(&q["accounts"]["acct-a"], QuotaPool::Gemini, &cfg, 0, reset_ep + 60);
    assert_eq!(ev_after.tier, QuotaTier::Green);
    assert_eq!(ev_after.raw_five_hour_pct, None);

    // When current is B(50%/60%, Green), post-reset A does NOT override measured B!
    let mut pc = BTreeMap::new();
    pc.insert(QuotaPool::Gemini, "acct-b".to_string());
    let d = select_account_for_new_session(&root, &state, &q, &pc, &BTreeMap::new(), "agy/gemini-4-neon", &cfg, reset_ep + 60);
    assert_eq!(d.selected_id.as_deref(), Some("acct-b"));
    assert!(!d.pointer_changed);
}

#[test]
fn carbon_counterexample_passive_exhausted_excludes_429_and_synthesizes_15m_reset() {
    // Transient 429 / RPM rate limits MUST NOT trigger passive exhaustion.
    for non_quota in [
        "HTTP 429 Too Many Requests",
        "429 rate limit exceeded",
        "rate_limit_exceeded: try again in 5s",
        "429 RESOURCE_EXHAUSTED: requests per minute limit",
        "capacity temporarily unavailable",
    ] {
        assert!(
            !is_quota_exhausted_error(non_quota),
            "429/rate-limit must NOT be treated as quota exhaustion: {non_quota}"
        );
    }
    for hard_quota in [
        "insufficient_quota: plan limit reached",
        "Error: quota exceeded for this account",
        "insufficient credit balance",
        "Five hour limit reached",
        "usage limit exceeded",
        "RESOURCE_EXHAUSTED: no tokens left",
        "Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 1h6m5s.",
        r#"AGY_ERROR: {"short_error":"RESOURCE_EXHAUSTED (code 429): Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 1h6m5s.","status":"RESOURCE_EXHAUSTED","error_code":429,"code_kind":"http","retryable":true}"#,
        "429 RESOURCE_EXHAUSTED: quota reached",
    ] {
        assert!(
            is_quota_exhausted_error(hard_quota),
            "hard quota error should match: {hard_quota}"
        );
    }

    // Passive exhaustion with NO prior cache synthesizes resetAt = now + 15m and preserves weekly/history.
    let base = TempHome::create().unwrap();
    let state_root = base.path.join("state");
    fs::create_dir_all(&state_root).unwrap();
    let now_ep = iso_epoch("2026-11-27T10:00:00Z").unwrap();
    save_quota_cache_in(
        &state_root,
        &json!({
            "schemaVersion": 1,
            "updatedEpoch": now_ep - 300,
            "accounts": {
                "acct-a": {
                    "ok": true,
                    "fetchedEpoch": now_ep - 300,
                    "entries": [
                        {"pool": "Gemini Models", "window": "weekly", "remainingPct": 77.0, "resetAt": "2026-12-04T00:00:00Z"}
                    ],
                    "history": [{"epoch": now_ep - 300, "weekly": 77.0}]
                }
            }
        }),
    )
    .unwrap();

    mark_slot_quota_exhausted_passive_in(&state_root, "acct-a", "agy/gemini-4-neon", now_ep).unwrap();
    let cache = load_quota_cache_in(&state_root);
    let acct = &cache["accounts"]["acct-a"];
    // Preserves original account fetchedEpoch, weekly, and history.
    assert_eq!(acct["fetchedEpoch"].as_i64(), Some(now_ep - 300));
    assert_eq!(acct["history"].as_array().unwrap().len(), 1);
    let fh_entry = acct["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| s(e, "window") == "fiveHour")
        .expect("synthesized fiveHour passive entry");
    assert_eq!(s(fh_entry, "source"), "passive_error");
    assert_eq!(fh_entry["remainingPct"].as_f64(), Some(0.0));
    let expected_reset = format_epoch(now_ep + 900, false, "%Y-%m-%dT%H:%M:%SZ");
    assert_eq!(s(fh_entry, "resetAt"), expected_reset);

    // Immediately Red; expires after 15m + 60s buffer so it never permanently locks out.
    let cfg = enabled_cfg();
    let ev_now = evaluate_slot_pool(acct, QuotaPool::Gemini, &cfg, 0, now_ep + 60);
    assert_eq!(ev_now.tier, QuotaTier::Red);
    assert!(ev_now.passive_exhausted);
    let ev_expired = evaluate_slot_pool(acct, QuotaPool::Gemini, &cfg, 0, now_ep + 900 + 60);
    assert!(!ev_expired.passive_exhausted);
    assert_eq!(ev_expired.tier, QuotaTier::Green);
}

#[test]
fn carbon_counterexample_stale_cache_is_unknown_and_401_excludes_slot() {
    let (_base, root, _, _, state) = setup_two_test_slots();
    let now_ep = iso_epoch("2026-11-27T10:00:00Z").unwrap();
    let cfg = enabled_cfg();
    let mut pc = BTreeMap::new();
    pc.insert(QuotaPool::Gemini, "acct-a".to_string());

    // acct-a has very stale data (>2h for 5h, >24h for 7d) showing low 5% -> degraded to Unknown (Green),
    // so it MUST maintain current acct-a instead of switching on stale numbers!
    let stale_q = json!({
        "accounts": {
            "acct-a": {
                "ok": true,
                "fetchedEpoch": now_ep - 25 * 3600,
                "entries": [
                    {"pool": "Gemini Models", "window": "fiveHour", "remainingPct": 5.0, "resetAt": "2026-11-28T00:00:00Z"},
                    {"pool": "Gemini Models", "window": "weekly", "remainingPct": 5.0, "resetAt": "2026-12-04T00:00:00Z"}
                ]
            },
            "acct-b": {
                "ok": true,
                "fetchedEpoch": now_ep,
                "entries": [
                    {"pool": "Gemini Models", "window": "fiveHour", "remainingPct": 90.0, "resetAt": "2026-11-27T15:00:00Z"},
                    {"pool": "Gemini Models", "window": "weekly", "remainingPct": 90.0, "resetAt": "2026-12-04T00:00:00Z"}
                ]
            }
        }
    });
    let ev_stale = evaluate_slot_pool(&stale_q["accounts"]["acct-a"], QuotaPool::Gemini, &cfg, 0, now_ep);
    assert!(ev_stale.unknown);
    assert_eq!(ev_stale.tier, QuotaTier::Green);
    let d = select_account_for_new_session(&root, &state, &stale_q, &pc, &BTreeMap::new(), "agy/gemini-4-neon", &cfg, now_ep);
    assert_eq!(d.selected_id.as_deref(), Some("acct-a"));
    assert!(!d.pointer_changed);

    // 401 authFailedEpoch excludes acct-a even if old cached quota was 90%.
    let future_ep = epoch() as i64 + 3600;
    let auth_failed_q = json!({
        "accounts": {
            "acct-a": {
                "ok": false,
                "fetchedEpoch": now_ep - 600,
                "authFailedEpoch": future_ep,
                "entries": [
                    {"pool": "Gemini Models", "window": "fiveHour", "remainingPct": 90.0, "resetAt": "2026-11-27T15:00:00Z"}
                ]
            },
            "acct-b": {
                "ok": true,
                "fetchedEpoch": now_ep,
                "entries": [
                    {"pool": "Gemini Models", "window": "fiveHour", "remainingPct": 80.0, "resetAt": "2026-11-27T15:00:00Z"}
                ]
            }
        }
    });
    assert!(check_slot_health(&root, &state, &auth_failed_q, "acct-a").is_err());
    let d_auth = select_account_for_new_session(&root, &state, &auth_failed_q, &pc, &BTreeMap::new(), "agy/gemini-4-neon", &cfg, now_ep);
    assert_eq!(d_auth.selected_id.as_deref(), Some("acct-b"));
}

#[test]
fn carbon_counterexample_prepare_active_never_triggers_auto_switch() {
    let (_base, root, real_home, real_cfg, _state) = setup_two_test_slots();
    let now_ep = iso_epoch("2026-11-27T10:00:00Z").unwrap();
    let cfg = enabled_cfg();
    // acct-a (active) is 0% Red, acct-b is 95% Green.
    let q = mk_pool_quota(now_ep, (0.0, 50.0), (95.0, 95.0), "2026-11-27T15:00:00Z");

    // allow_auto_switch = false (used by `prepare_active` / `probe`) MUST keep active acct-a!
    let (prep_active, ptr_upd) = AgyCredOverlay::prepare_for_session_full(
        &root,
        &real_home,
        &real_cfg,
        None,
        None,
        "",
        "",
        false,
        &cfg,
        &q,
        &BTreeMap::new(),
        &BTreeMap::new(),
        now_ep,
    )
    .unwrap();
    assert_eq!(prep_active.account_id.as_deref(), Some("acct-a"));
    assert!(prep_active.switched.is_none());
    assert!(ptr_upd.is_none());

    // Contrast: allow_auto_switch = true for new session switches to acct-b and updates pointer!
    let (prep_new, ptr_upd2) = AgyCredOverlay::prepare_for_session_full(
        &root,
        &real_home,
        &real_cfg,
        None,
        None,
        "agy/gemini-4-neon",
        "high",
        true,
        &cfg,
        &q,
        &BTreeMap::new(),
        &BTreeMap::new(),
        now_ep,
    )
    .unwrap();
    assert_eq!(prep_new.account_id.as_deref(), Some("acct-b"));
    assert_eq!(prep_new.switched.as_ref().unwrap().kind, "auto");
    assert_eq!(ptr_upd2, Some((QuotaPool::Gemini, "acct-b".to_string())));
}

#[test]
fn carbon_counterexample_unified_pool_matching_and_unknown_model_safety() {
    for m in [
        "agy/gemini-4-neon",
        "neon",
        "carbon",
        "agy/gemini-4-carbon",
        "hydrogen",
        "agy/gemini-4-hydrogen",
        "gemini-2.5-flash",
        "gemini-2.5-pro",
    ] {
        assert_eq!(classify_model_pool(m), Some(QuotaPool::Gemini), "model={m}");
        assert!(model_matches_pool(m, "Gemini Models"));
        assert!(!model_matches_pool(m, "Claude and GPT models"));
    }
    for m in [
        "agy/claude-opus-4-6-thinking",
        "claude-sonnet-4",
        "haiku",
        "openai/gpt-5.4-pro",
        "codex",
    ] {
        assert_eq!(classify_model_pool(m), Some(QuotaPool::ClaudeGpt), "model={m}");
        assert!(model_matches_pool(m, "Claude and GPT models"));
        assert!(!model_matches_pool(m, "Gemini Models"));
    }
    assert_eq!(classify_model_pool("provider/mystery-v1"), None);
    assert_eq!(classify_model_pool(""), None);

    // Unknown model reads active_id (avoids 0%) and NEVER mutates poolCurrent!
    let (_base, root, _, _, state) = setup_two_test_slots();
    let now_ep = iso_epoch("2026-11-27T10:00:00Z").unwrap();
    let cfg = enabled_cfg();
    let mut pc = BTreeMap::new();
    pc.insert(QuotaPool::Gemini, "acct-b".to_string());
    let q_ok = mk_pool_quota(now_ep, (60.0, 60.0), (90.0, 90.0), "2026-11-27T15:00:00Z");
    let d1 = select_account_for_new_session(&root, &state, &q_ok, &pc, &BTreeMap::new(), "agy/mystery-v1", &cfg, now_ep);
    assert_eq!(d1.selected_id.as_deref(), Some("acct-a")); // active_id, not poolCurrent
    assert!(!d1.pointer_changed);

    let q_zero = mk_pool_quota(now_ep, (0.0, 60.0), (90.0, 90.0), "2026-11-27T15:00:00Z");
    let d2 = select_account_for_new_session(&root, &state, &q_zero, &pc, &BTreeMap::new(), "agy/mystery-v1", &cfg, now_ep);
    assert_eq!(d2.selected_id.as_deref(), Some("acct-b")); // avoids 0% slot
    assert!(!d2.pointer_changed); // NEVER overwrites poolCurrent
}

#[test]
fn singleflight_refresh_dedups_concurrent_callers_respects_15m_and_failure_backoff() {
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;

    let (base, root, _, _, _state) = setup_two_test_slots();
    let state_root = base.path.join("state");
    fs::create_dir_all(&state_root).unwrap();
    let now_ep = iso_epoch("2026-11-27T10:00:00Z").unwrap();

    let calls = Arc::new(AtomicUsize::new(0));
    let opts = QuotaRefreshOptions::auto_stale(900, None);

    // Two threads call refresh simultaneously when cache is empty -> singleflight lock + double-check
    // guarantees each slot is fetched ONLY ONCE (2 total slot fetches, not 4).
    thread::scope(|sc| {
        let mut hs = Vec::new();
        for _ in 0..2 {
            let root_ref = &root;
            let state_ref = &state_root;
            let opts_ref = &opts;
            let calls_c = calls.clone();
            hs.push(sc.spawn(move || {
                refresh_quotas_singleflight_in(
                    root_ref,
                    state_ref,
                    opts_ref,
                    || now_ep,
                    |id, email| {
                        calls_c.fetch_add(1, Ordering::SeqCst);
                        thread::sleep(Duration::from_millis(80));
                        SlotQuotaFetch {
                            id: id.to_string(),
                            ok: true,
                            identity_mismatch: false,
                            expected_email: email.to_string(),
                            observed_email: String::new(),
                            error: None,
                            parsed: ParsedAgyUsage {
                                entries: vec![QuotaPoolEntry {
                                    pool: "Gemini Models".into(),
                                    window: "fiveHour".into(),
                                    window_label: "Five Hour Limit Remaining".into(),
                                    remaining_pct: 88.0,
                                    reset_at: "2026-11-27T15:00:00Z".into(),
                                }],
                                unknown_lines: vec![],
                            },
                            refreshed_creds: 0,
                        }
                    },
                )
                .unwrap()
            }));
        }
        for h in hs {
            let _ = h.join().unwrap();
        }
    });
    assert_eq!(calls.load(Ordering::SeqCst), 2, "2 slots fetched once total across 2 concurrent threads");

    // Within 15m (now + 600s): 0 fetches.
    let calls_before = calls.load(Ordering::SeqCst);
    let _ = refresh_quotas_singleflight_in(
        &root,
        &state_root,
        &opts,
        || now_ep + 600,
        |id, email| {
            calls.fetch_add(1, Ordering::SeqCst);
            SlotQuotaFetch::error_result(id, email, "should not be called".into())
        },
    )
    .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), calls_before);

    // Forced (`--quota` / `Q`): penetrates 15m throttle!
    let _ = refresh_quotas_singleflight_in(
        &root,
        &state_root,
        &QuotaRefreshOptions::forced(),
        || now_ep + 600,
        |id, email| {
            calls.fetch_add(1, Ordering::SeqCst);
            SlotQuotaFetch::error_result(id, email, "network timeout".into())
        },
    )
    .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), calls_before + 2);
    // Failed fetch preserves prior entries & fetchedEpoch, and triggers 5m backoff!
    let after_fail = load_quota_cache_in(&state_root);
    assert_eq!(after_fail["accounts"]["acct-a"]["fetchedEpoch"].as_i64(), Some(now_ep));
    assert_eq!(after_fail["accounts"]["acct-a"]["entries"].as_array().unwrap().len(), 1);
    assert_eq!(after_fail["accounts"]["acct-a"]["lastAttemptEpoch"].as_i64(), Some(now_ep + 600));

    // Even past 15m from original fetch (now + 950s, but only 350s? wait: 600 + 200 = 800 -> within 5m backoff):
    // check now_ep + 700 (only 100s after failed attempt at +600) with min_interval=60 -> skipped due to 5m backoff!
    let backoff_opts = QuotaRefreshOptions::auto_stale(60, None);
    let calls_before_backoff = calls.load(Ordering::SeqCst);
    let _ = refresh_quotas_singleflight_in(
        &root,
        &state_root,
        &backoff_opts,
        || now_ep + 700,
        |id, email| {
            calls.fetch_add(1, Ordering::SeqCst);
            SlotQuotaFetch::error_result(id, email, "should back off".into())
        },
    )
    .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), calls_before_backoff);
}

#[test]
fn pick_report_and_format_account_switch_line_cover_all_kinds_without_emails() {
    let (_base, root, _, _, state) = setup_two_test_slots();
    let now_ep = iso_epoch("2026-11-27T10:00:00Z").unwrap();
    let cfg = enabled_cfg();
    let q = mk_pool_quota(now_ep, (20.0, 80.0), (90.0, 85.0), "2026-11-27T15:00:00Z");
    let rep = build_pick_report_in(
        &root,
        &state,
        &q,
        &BTreeMap::new(),
        &BTreeMap::new(),
        Some("neon"),
        Some("agy/gemini-4-neon"),
        &cfg,
        now_ep,
    );
    assert_eq!(rep["selected"], "acct-b");
    assert_eq!(rep["wouldSwitch"], true);
    assert_eq!(rep["pool"], "gemini");
    assert!(!rep.to_string().contains("example.test"), "pick report must not leak emails");

    let auto_line = format_account_switch_line(
        &json!({"kind": "auto", "from": "acct-a", "to": "acct-b", "reason": "acct-a 黄档"}),
        false,
    )
    .unwrap();
    assert!(auto_line.starts_with("自动选号：acct-a → acct-b"));
    let handoff_line = format_account_switch_line(
        &json!({"kind": "handoff", "from": "acct-a", "to": "acct-b", "reason": "运行中额度耗尽"}),
        false,
    )
    .unwrap();
    assert!(handoff_line.starts_with("中途换号接力：acct-a → acct-b"));
    let rev_handoff = format_account_switch_line(
        &json!({"kind": "handoff", "from": "acct-a", "to": "acct-b", "reason": "完整模板换号重审"}),
        true,
    )
    .unwrap();
    assert!(rev_handoff.starts_with("审查换号重审：acct-a → acct-b"));
}

#[test]
fn legacy_accounts_json_without_mode_defaults_to_fixed_and_pick_reports_fixed_slot() {
    let (_base, root, _, _, _) = setup_two_test_slots();
    let now_ep = iso_epoch("2026-11-27T10:00:00Z").unwrap();
    let cfg = enabled_cfg();
    // Legacy accounts.json has NO "mode" field -> must be treated as fixed mode!
    let legacy_state = json!({
        "schemaVersion": SCHEMA_VERSION,
        "active": "acct-a",
        "accounts": {
            "acct-a": {"id": "acct-a", "email": "a@example.test"},
            "acct-b": {"id": "acct-b", "email": "b@example.test"}
        }
    });
    assert!(!is_auto_mode_state(&legacy_state));

    // Even though acct-a is 10% Yellow and acct-b is 95% Green, fixed mode stays on acct-a!
    let q = mk_pool_quota(now_ep, (10.0, 80.0), (95.0, 95.0), "2026-11-27T15:00:00Z");
    let d = select_account_for_new_session(
        &root,
        &legacy_state,
        &q,
        &BTreeMap::new(),
        &BTreeMap::new(),
        "agy/gemini-4-neon",
        &cfg,
        now_ep,
    );
    assert_eq!(d.selected_id.as_deref(), Some("acct-a"));
    assert!(!d.pointer_changed);
    assert!(d.switched.is_none());

    // `pick` in fixed mode works cleanly and reports the fixed active slot.
    let rep = build_pick_report_in(
        &root,
        &legacy_state,
        &q,
        &BTreeMap::new(),
        &BTreeMap::new(),
        Some("neon"),
        Some("agy/gemini-4-neon"),
        &cfg,
        now_ep,
    );
    assert_eq!(rep["mode"], "fixed");
    assert_eq!(rep["selected"], "acct-a");
    assert_eq!(rep["wouldSwitch"], false);
    assert!(s(&rep, "reason").contains("固定号"));

    // `derive_id` never collides with reserved `"auto"`.
    assert_ne!(derive_id("auto@example.test", &Map::new()), "auto");
}

#[test]
fn build_quota_history_point_records_reset_epochs_and_isolates_same_cycle() {
    let now_ep = iso_epoch("2026-11-27T10:00:00Z").unwrap();
    let reset_5h = "2026-11-27T14:30:00Z";
    let reset_7d = "2026-12-04T07:00:00Z";
    let entries = vec![
        QuotaPoolEntry {
            pool: "Gemini Models".into(),
            window: "fiveHour".into(),
            window_label: "Five Hour Limit Remaining".into(),
            remaining_pct: 80.0,
            reset_at: reset_5h.into(),
        },
        QuotaPoolEntry {
            pool: "Gemini Models".into(),
            window: "weekly".into(),
            window_label: "Weekly Limit Remaining".into(),
            remaining_pct: 65.0,
            reset_at: reset_7d.into(),
        },
        QuotaPoolEntry {
            pool: "Claude and GPT models".into(),
            window: "fiveHour".into(),
            window_label: "Five Hour Limit Remaining".into(),
            remaining_pct: 100.0,
            reset_at: "1970-01-01T00:00:00Z".into(),
        },
    ];
    let pt = build_quota_history_point(now_ep, &entries).expect("history point");
    assert_eq!(
        pt["pools"]["Gemini Models"]["fiveHourResetEp"].as_i64(),
        iso_epoch(reset_5h)
    );
    assert_eq!(
        pt["pools"]["Gemini Models"]["weeklyResetEp"].as_i64(),
        iso_epoch(reset_7d)
    );
    assert_eq!(
        pt["pools"]["Claude and GPT models"]["fiveHourResetEp"].as_i64(),
        Some(0)
    );

    // Cross-reset contamination test: previous cycle ended 20m ago at 98%, new cycle started 15m ago at 96%.
    // With `fiveHourResetEp` recorded, previous cycle MUST NOT be mixed into current cycle!
    let cur_reset_ep = now_ep + 4 * 3600 + 45 * 60; // started 15m ago
    let prev_reset_ep = now_ep - 20 * 60;
    let cur_reset_iso = format_epoch(cur_reset_ep, false, "%Y-%m-%dT%H:%M:%SZ");
    let acct_quota = json!({
        "ok": true,
        "fetchedEpoch": now_ep,
        "entries": [
            {
                "pool": "Gemini Models",
                "window": "fiveHour",
                "remainingPct": 96.0,
                "resetAt": cur_reset_iso
            }
        ],
        "history": [
            {
                "epoch": now_ep - 40 * 60,
                "pools": {
                    "Gemini Models": {
                        "fiveHour": 98.0,
                        "fiveHourResetEp": prev_reset_ep
                    }
                }
            },
            {
                "epoch": now_ep,
                "pools": {
                    "Gemini Models": {
                        "fiveHour": 96.0,
                        "fiveHourResetEp": cur_reset_ep
                    }
                }
            }
        ]
    });
    let cfg = AgyAutoSwitchConfig::default();
    let st = evaluate_pool_quota(&acct_quota, QuotaPool::Gemini, &cfg, 1, 1, true, now_ep);
    assert!(
        matches!(
            st.eta_five_hour,
            QuotaEta::Insufficient {
                reason: "too_early",
                ..
            }
        ),
        "15m into fresh cycle must be Insufficient(too_early), got {:?}",
        st.eta_five_hour
    );
}

#[test]
fn pool_quota_eta_gates_insufficient_idle_multi_machine_and_cap_at_reset() {
    let cfg = AgyAutoSwitchConfig::default();
    let base_ep = iso_epoch("2026-11-27T10:00:00Z").unwrap();

    // 1. Reproduce 03:04 complaint: 20m observed (< 25m), 90% remaining, 27m wall clock -> Insufficient, no alert!
    let t_start = base_ep - 27 * 60;
    let reset_ep = t_start + FIVE_HOUR_WINDOW_SECS;
    let fetched_ep = t_start + 20 * 60;
    let reset_iso = format_epoch(reset_ep, false, "%Y-%m-%dT%H:%M:%SZ");
    let fresh_quota = json!({
        "ok": true,
        "fetchedEpoch": fetched_ep,
        "entries": [{
            "pool": "Gemini Models",
            "window": "fiveHour",
            "remainingPct": 90.0,
            "resetAt": reset_iso
        }],
        "history": [{
            "epoch": fetched_ep,
            "pools": { "Gemini Models": { "fiveHour": 90.0, "fiveHourResetEp": reset_ep } }
        }]
    });
    let st_fresh = evaluate_pool_quota(&fresh_quota, QuotaPool::Gemini, &cfg, 1, 1, true, base_ep);
    assert!(matches!(
        st_fresh.eta_five_hour,
        QuotaEta::Insufficient {
            reason: "too_early",
            elapsed_mins: Some(27)
        }
    ));

    // 2. Idle gate vs multi-machine remote burn:
    //    - k_run == 0 and no recent drop -> Idle
    //    - k_run == 0, selected, fresh (<20m), recent drop > 0 -> NOT Idle (remote machine is burning)
    let active_reset_ep = base_ep + 3 * 3600; // started 2h ago
    let active_reset_iso = format_epoch(active_reset_ep, false, "%Y-%m-%dT%H:%M:%SZ");
    let steady_idle = json!({
        "ok": true,
        "fetchedEpoch": base_ep - 300,
        "entries": [{
            "pool": "Gemini Models",
            "window": "fiveHour",
            "remainingPct": 40.0,
            "resetAt": active_reset_iso
        }],
        "history": [
            { "epoch": base_ep - 2100, "pools": { "Gemini Models": { "fiveHour": 55.0, "fiveHourResetEp": active_reset_ep } } },
            { "epoch": base_ep - 1200, "pools": { "Gemini Models": { "fiveHour": 40.0, "fiveHourResetEp": active_reset_ep } } },
            { "epoch": base_ep - 300,  "pools": { "Gemini Models": { "fiveHour": 40.0, "fiveHourResetEp": active_reset_ep } } }
        ]
    });
    let st_idle = evaluate_pool_quota(&steady_idle, QuotaPool::Gemini, &cfg, 0, 0, true, base_ep);
    assert_eq!(st_idle.eta_five_hour, QuotaEta::Idle);

    let remote_burn = json!({
        "ok": true,
        "fetchedEpoch": base_ep - 300,
        "entries": [{
            "pool": "Gemini Models",
            "window": "fiveHour",
            "remainingPct": 35.0,
            "resetAt": active_reset_iso
        }],
        "history": [
            { "epoch": base_ep - 2100, "pools": { "Gemini Models": { "fiveHour": 55.0, "fiveHourResetEp": active_reset_ep } } },
            { "epoch": base_ep - 1200, "pools": { "Gemini Models": { "fiveHour": 45.0, "fiveHourResetEp": active_reset_ep } } },
            { "epoch": base_ep - 300,  "pools": { "Gemini Models": { "fiveHour": 35.0, "fiveHourResetEp": active_reset_ep } } }
        ]
    });
    let st_remote = evaluate_pool_quota(&remote_burn, QuotaPool::Gemini, &cfg, 0, 0, true, base_ep);
    assert!(
        matches!(st_remote.eta_five_hour, QuotaEta::DepletesIn { alert: false, .. }),
        "remote burn with k_run=0 must not be falsely silenced to Idle: {:?}",
        st_remote.eta_five_hour
    );
    // Same state with k_run=2, k_write=2 -> unified eff_5h = 35 - 10 = 25 (Yellow tier) AND alert = true!
    let st_local = evaluate_pool_quota(&remote_burn, QuotaPool::Gemini, &cfg, 2, 2, true, base_ep);
    assert_eq!(st_local.tier, QuotaTier::Yellow);
    assert_eq!(st_local.eff_five_hour_pct, Some(25.0));
    match st_local.eta_five_hour {
        QuotaEta::DepletesIn { fast_m, mid_m, alert, .. } => {
            assert!(alert);
            assert!(fast_m <= mid_m);
            assert!(mid_m * 60 < 3 * 3600, "ETA must stay strictly below resetAt");
        }
        ref other => panic!("expected DepletesIn(alert=true), got {other:?}"),
    }

    // 3. Weekly staleness split: 14h old cache -> auto-switch tier STILL sees weekly_pct (24h limit),
    //    while ETA returns Insufficient("stale") (12h limit)!
    let wk_reset_ep = base_ep + 5 * 86400;
    let wk_reset_iso = format_epoch(wk_reset_ep, false, "%Y-%m-%dT%H:%M:%SZ");
    let wk_14h_old = json!({
        "ok": true,
        "fetchedEpoch": base_ep - 14 * 3600,
        "entries": [{
            "pool": "Gemini Models",
            "window": "weekly",
            "remainingPct": 25.0,
            "resetAt": wk_reset_iso
        }],
        "history": []
    });
    let st_wk = evaluate_pool_quota(&wk_14h_old, QuotaPool::Gemini, &cfg, 1, 1, true, base_ep);
    assert_eq!(st_wk.tier, QuotaTier::Yellow, "24h auto-switch tier must remain unchanged");
    assert_eq!(st_wk.weekly_pct, Some(25.0));
    assert!(matches!(
        st_wk.eta_weekly,
        QuotaEta::Insufficient { reason: "stale", .. }
    ));
}

#[test]
fn replay_backtest_locks_5h_and_weekly_false_positive_rates() {
    let raw = include_str!("../../tests/fixtures/quota_replay_history.json");
    assert!(!raw.contains('@'), "public replay fixture must not contain emails");
    let doc: Value = serde_json::from_str(raw).expect("valid replay fixture JSON");
    let slots = doc["slots"].as_array().expect("slots array");
    assert_eq!(slots.len(), 2);

    let cfg = AgyAutoSwitchConfig::default();

    for min_sample_gap_secs in [0i64, 15 * 60i64] {
        let mut fp_5h = 0usize;
        let mut total_5h_non_exh = 0usize;
        let mut fp_7d = 0usize;
        let mut total_7d = 0usize;
        let mut saw_true_exh_alert = false;
        let mut post_reset_90_alerts = 0usize;

        for slot in slots {
            let hist_all = slot["history"].as_array().expect("history");

            // Replay 5h cycles
            for cyc in slot["cycles5h"].as_array().expect("cycles5h") {
                let s_idx = cyc["startIdx"].as_u64().unwrap() as usize;
                let e_idx = cyc["endIdx"].as_u64().unwrap() as usize;
                let reset_ep = cyc["resetEp"].as_i64().unwrap();
                let completed = b(cyc, "completed");
                let exhausted = b(cyc, "exhausted");
                let near_zero = b(cyc, "nearZeroManualSwitch");
                let true_zero_ep = cyc["trueZeroEp"].as_i64();
                let reset_iso = format_epoch(reset_ep, false, "%Y-%m-%dT%H:%M:%SZ");

                // Apply optional >=15m sampling throttle
                let mut sampled: Vec<Value> = Vec::new();
                let mut last_kept_ep = 0i64;
                for item in &hist_all[..=e_idx] {
                    let ep = item["epoch"].as_i64().unwrap();
                    if min_sample_gap_secs > 0 && last_kept_ep > 0 && ep - last_kept_ep < min_sample_gap_secs {
                        continue;
                    }
                    sampled.push(item.clone());
                    last_kept_ep = ep;
                }

                let seg_start_ep = hist_all[s_idx]["epoch"].as_i64().unwrap();
                for (si, pt) in sampled.iter().enumerate() {
                    let ep = pt["epoch"].as_i64().unwrap();
                    if ep < seg_start_ep {
                        continue;
                    }
                    let pct = pt["pools"]["Gemini Models"]["fiveHour"].as_f64().unwrap();
                    if pct <= 0.0 || pct >= 100.0 {
                        continue;
                    }
                    let prev_pct = if si > 0 && sampled[si - 1]["epoch"].as_i64().unwrap() >= seg_start_ep {
                        sampled[si - 1]["pools"]["Gemini Models"]["fiveHour"].as_f64().unwrap()
                    } else {
                        100.0
                    };
                    let k_run = usize::from(prev_pct > pct);
                    let acct_quota = json!({
                        "ok": true,
                        "fetchedEpoch": ep,
                        "entries": [{
                            "pool": "Gemini Models",
                            "window": "fiveHour",
                            "remainingPct": pct,
                            "resetAt": reset_iso
                        }],
                        "history": &sampled[..=si]
                    });
                    let st = evaluate_pool_quota(
                        &acct_quota,
                        QuotaPool::Gemini,
                        &cfg,
                        k_run,
                        k_run,
                        true,
                        ep,
                    );
                    let alerted = matches!(st.eta_five_hour, QuotaEta::DepletesIn { alert: true, .. });

                    // Post-reset high-margin check (first 30m with >= 88% remaining -> 0 alerts!)
                    let elapsed_from_start = ep - (reset_ep - FIVE_HOUR_WINDOW_SECS);
                    if elapsed_from_start <= 30 * 60 && pct >= 88.0 && alerted {
                        post_reset_90_alerts += 1;
                    }

                    if exhausted {
                        if let Some(tz) = true_zero_ep {
                            if ep < tz && alerted {
                                saw_true_exh_alert = true;
                                // At 73% remaining (~93m before T_zero), check ETA accuracy within ±15m!
                                if (pct - 73.0).abs() < 0.5 {
                                    if let QuotaEta::DepletesIn { mid_m, .. } = st.eta_five_hour {
                                        let actual_m = (tz - ep) / 60;
                                        let err = (mid_m as i64 - actual_m).abs();
                                        assert!(
                                            err <= 15,
                                            "true depletion ETA error too large at 73%: pred={mid_m}m actual={actual_m}m"
                                        );
                                    }
                                }
                            }
                        }
                    } else if completed && !near_zero {
                        total_5h_non_exh += 1;
                        if alerted {
                            fp_5h += 1;
                        }
                    }
                }
            }

            // Replay weekly cycles
            for cyc in slot["cycles7d"].as_array().expect("cycles7d") {
                let s_idx = cyc["startIdx"].as_u64().unwrap() as usize;
                let e_idx = cyc["endIdx"].as_u64().unwrap() as usize;
                let reset_ep = cyc["resetEp"].as_i64().unwrap();
                let reset_iso = format_epoch(reset_ep, false, "%Y-%m-%dT%H:%M:%SZ");

                let mut sampled: Vec<Value> = Vec::new();
                let mut last_kept_ep = 0i64;
                for item in &hist_all[..=e_idx] {
                    let ep = item["epoch"].as_i64().unwrap();
                    if min_sample_gap_secs > 0 && last_kept_ep > 0 && ep - last_kept_ep < min_sample_gap_secs {
                        continue;
                    }
                    sampled.push(item.clone());
                    last_kept_ep = ep;
                }
                let seg_start_ep = hist_all[s_idx]["epoch"].as_i64().unwrap();
                for (si, pt) in sampled.iter().enumerate() {
                    let ep = pt["epoch"].as_i64().unwrap();
                    if ep < seg_start_ep {
                        continue;
                    }
                    let pct = pt["pools"]["Gemini Models"]["weekly"].as_f64().unwrap();
                    if pct <= 0.0 || pct >= 100.0 {
                        continue;
                    }
                    let prev_pct = if si > 0 && sampled[si - 1]["epoch"].as_i64().unwrap() >= seg_start_ep {
                        sampled[si - 1]["pools"]["Gemini Models"]["weekly"].as_f64().unwrap()
                    } else {
                        100.0
                    };
                    let k_run = usize::from(prev_pct > pct);
                    let acct_quota = json!({
                        "ok": true,
                        "fetchedEpoch": ep,
                        "entries": [{
                            "pool": "Gemini Models",
                            "window": "weekly",
                            "remainingPct": pct,
                            "resetAt": reset_iso
                        }],
                        "history": &sampled[..=si]
                    });
                    let st = evaluate_pool_quota(
                        &acct_quota,
                        QuotaPool::Gemini,
                        &cfg,
                        k_run,
                        k_run,
                        true,
                        ep,
                    );
                    total_7d += 1;
                    if matches!(st.eta_weekly, QuotaEta::DepletesIn { alert: true, .. }) {
                        fp_7d += 1;
                    }
                }
            }
        }

        assert!(total_5h_non_exh >= 50, "expected >=50 non-exhausted 5h points, got {total_5h_non_exh}");
        assert!(total_7d >= 100, "expected >=100 weekly points, got {total_7d}");
        let fpr_5h = (fp_5h as f64) / (total_5h_non_exh as f64);
        assert!(
            fpr_5h <= 0.03,
            "5h FPR regression (throttle={min_sample_gap_secs}s): {fp_5h}/{total_5h_non_exh} = {:.1}%",
            fpr_5h * 100.0
        );
        assert_eq!(
            fp_7d, 0,
            "weekly FPR regression (throttle={min_sample_gap_secs}s): {fp_7d}/{total_7d}"
        );
        assert_eq!(
            post_reset_90_alerts, 0,
            "post-reset high-margin (>=88% within 30m) must have 0 alerts"
        );
        if min_sample_gap_secs == 0 {
            assert!(
                saw_true_exh_alert,
                "true exhaustion cycle must trigger a pre-depletion alert"
            );
        }
    }
}

fn mk_shadow_snap(
    mode: &str,
    active: &str,
    accounts: Value,
    auto_switch: Option<Value>,
) -> Value {
    let mut v = json!({
        "mode": mode,
        "active": active,
        "accounts": accounts,
    });
    if let Some(asw) = auto_switch {
        v["autoSwitch"] = asw;
    }
    v
}

#[test]
fn shadow_headroom_fits_when_remaining_covers_writers_plus_one() {
    let now_ep: i64 = 1_780_000_000;
    let snap = mk_shadow_snap(
        "fixed",
        "work",
        json!([{
            "id": "work",
            "active": true,
            "quota": {
                "ok": true,
                "fetchedEpoch": now_ep - 300,
                "entries": [{
                    "pool": "Gemini Models",
                    "window": "fiveHour",
                    "remainingPct": 40.0,
                    "resetInSeconds": 10800
                }]
            },
            "quotaEstimate": {
                "pools": [{
                    "pool": "Gemini Models",
                    "tier": "yellow",
                    "fiveHour": {
                        "status": "depletes",
                        "alert": true,
                        "midMinutes": 100
                    },
                    "weekly": {
                        "status": "safe"
                    }
                }]
            }
        }]),
        None,
    );
    let mut writers = BTreeMap::new();
    writers.insert(("work".to_string(), QuotaPool::Gemini), 1);
    // active_writes = 1 -> needs (1 + 1) * 45 = 90m <= 100m -> Fits
    let res = check_write_quota_headroom_from_snapshot(
        &snap,
        QuotaPool::Gemini,
        &writers,
        Some(45),
        now_ep,
    );
    assert_eq!(res, HeadroomCheck::Fits);

    // Safe-only window also fits.
    let safe_snap = mk_shadow_snap(
        "fixed",
        "work",
        json!([{
            "id": "work",
            "active": true,
            "quota": { "ok": true, "fetchedEpoch": now_ep - 60, "entries": [] },
            "quotaEstimate": {
                "pools": [{
                    "pool": "Gemini Models",
                    "tier": "green",
                    "fiveHour": { "status": "safe" },
                    "weekly": { "status": "idle" }
                }]
            }
        }]),
        None,
    );
    assert_eq!(
        check_write_quota_headroom_from_snapshot(
            &safe_snap,
            QuotaPool::Gemini,
            &writers,
            Some(45),
            now_ep,
        ),
        HeadroomCheck::Fits
    );
}

#[test]
fn shadow_headroom_would_hold_when_remaining_below_required() {
    let now_ep: i64 = 1_780_000_000;
    let snap = mk_shadow_snap(
        "fixed",
        "work",
        json!([{
            "id": "work",
            "active": true,
            "quota": {
                "ok": true,
                "fetchedEpoch": now_ep - 420,
                "entries": [{
                    "pool": "Gemini Models",
                    "window": "fiveHour",
                    "remainingPct": 25.0,
                    "resetInSeconds": 9000
                }]
            },
            "quotaEstimate": {
                "pools": [{
                    "pool": "Gemini Models",
                    "tier": "yellow",
                    "fiveHour": {
                        "status": "depletes",
                        "alert": true,
                        "midMinutes": 75
                    },
                    "weekly": {
                        "status": "depletes",
                        "alert": false,
                        "midMinutes": 200
                    }
                }]
            }
        }]),
        None,
    );
    let mut writers = BTreeMap::new();
    writers.insert(("work".to_string(), QuotaPool::Gemini), 1);
    // active_writes = 1 -> required = (1 + 1) * 45 = 90m > 75m -> WouldHold
    let res = check_write_quota_headroom_from_snapshot(
        &snap,
        QuotaPool::Gemini,
        &writers,
        Some(45),
        now_ep,
    );
    assert_eq!(
        res,
        HeadroomCheck::WouldHold(HeadroomDecision {
            pool: QuotaPool::Gemini,
            account_id: "work".to_string(),
            window: "fiveHour".to_string(),
            remaining_minutes: 75,
            required_minutes: 90,
            median_write_minutes: 45,
            active_writes: 1,
            cache_age_seconds: 420,
        })
    );

    // Auto mode: another healthy Green account can take over -> Fits.
    let auto_green_snap = mk_shadow_snap(
        "auto",
        "a",
        json!([
            {
                "id": "a",
                "active": true,
                "quota": {
                    "ok": true,
                    "fetchedEpoch": now_ep - 180,
                    "entries": [{
                        "pool": "Gemini Models",
                        "window": "fiveHour",
                        "remainingPct": 15.0,
                        "resetInSeconds": 9000
                    }]
                },
                "quotaEstimate": {
                    "pools": [{
                        "pool": "Gemini Models",
                        "tier": "yellow",
                        "fiveHour": { "status": "depletes", "alert": true, "midMinutes": 30 }
                    }]
                }
            },
            {
                "id": "b",
                "active": false,
                "quota": {
                    "ok": true,
                    "fetchedEpoch": now_ep - 180,
                    "entries": [{
                        "pool": "Gemini Models",
                        "window": "fiveHour",
                        "remainingPct": 90.0,
                        "resetInSeconds": 14400
                    }]
                },
                "quotaEstimate": {
                    "pools": [{
                        "pool": "Gemini Models",
                        "tier": "green",
                        "fiveHour": { "status": "safe" }
                    }]
                }
            }
        ]),
        Some(json!({
            "enabled": true,
            "poolSummary": { "gemini": { "selected": "a" } }
        })),
    );
    assert_eq!(
        check_write_quota_headroom_from_snapshot(
            &auto_green_snap,
            QuotaPool::Gemini,
            &writers,
            Some(45),
            now_ep,
        ),
        HeadroomCheck::Fits
    );

    // Auto mode: both accounts yellow, combined 15% + 15% = 30% -> scale 2.0 -> 30m * 2 = 60m < 90m -> WouldHold.
    let auto_both_low_snap = mk_shadow_snap(
        "auto",
        "a",
        json!([
            {
                "id": "a",
                "active": true,
                "quota": {
                    "ok": true,
                    "fetchedEpoch": now_ep - 180,
                    "entries": [{
                        "pool": "Gemini Models",
                        "window": "fiveHour",
                        "remainingPct": 15.0,
                        "resetInSeconds": 9000
                    }]
                },
                "quotaEstimate": {
                    "pools": [{
                        "pool": "Gemini Models",
                        "tier": "yellow",
                        "fiveHour": { "status": "depletes", "alert": true, "midMinutes": 30 }
                    }]
                }
            },
            {
                "id": "b",
                "active": false,
                "quota": {
                    "ok": true,
                    "fetchedEpoch": now_ep - 180,
                    "entries": [{
                        "pool": "Gemini Models",
                        "window": "fiveHour",
                        "remainingPct": 15.0,
                        "resetInSeconds": 9000
                    }]
                },
                "quotaEstimate": {
                    "pools": [{
                        "pool": "Gemini Models",
                        "tier": "yellow",
                        "fiveHour": { "status": "depletes", "alert": true, "midMinutes": 30 }
                    }]
                }
            }
        ]),
        Some(json!({
            "enabled": true,
            "poolSummary": { "gemini": { "selected": "a" } }
        })),
    );
    let mut auto_writers = BTreeMap::new();
    auto_writers.insert(("a".to_string(), QuotaPool::Gemini), 1);
    match check_write_quota_headroom_from_snapshot(
        &auto_both_low_snap,
        QuotaPool::Gemini,
        &auto_writers,
        Some(45),
        now_ep,
    ) {
        HeadroomCheck::WouldHold(d) => {
            assert_eq!(d.remaining_minutes, 60);
            assert_eq!(d.required_minutes, 90);
            assert_eq!(d.active_writes, 1);
        }
        other => panic!("expected WouldHold in auto all-low, got {other:?}"),
    }
}

#[test]
fn shadow_headroom_unknown_when_cache_older_than_20m() {
    let now_ep: i64 = 1_780_000_000;
    let mk = |age: i64| {
        mk_shadow_snap(
            "fixed",
            "work",
            json!([{
                "id": "work",
                "active": true,
                "quota": {
                    "ok": true,
                    "fetchedEpoch": now_ep - age,
                    "entries": [{
                        "pool": "Gemini Models",
                        "window": "fiveHour",
                        "remainingPct": 10.0,
                        "resetInSeconds": 9000
                    }]
                },
                "quotaEstimate": {
                    "pools": [{
                        "pool": "Gemini Models",
                        "tier": "yellow",
                        "fiveHour": { "status": "depletes", "alert": true, "midMinutes": 15 }
                    }]
                }
            }]),
            None,
        )
    };
    let writers = BTreeMap::new();
    // 20m + 1s = 1201s -> StaleCache (must NOT emit WouldHold)
    assert_eq!(
        check_write_quota_headroom_from_snapshot(
            &mk(SHADOW_HEADROOM_MAX_CACHE_AGE_SECS + 1),
            QuotaPool::Gemini,
            &writers,
            Some(45),
            now_ep,
        ),
        HeadroomCheck::Unknown(HeadroomUnknownReason::StaleCache)
    );
    // Exactly 20m = 1200s -> still fresh, triggers WouldHold
    assert!(matches!(
        check_write_quota_headroom_from_snapshot(
            &mk(SHADOW_HEADROOM_MAX_CACHE_AGE_SECS),
            QuotaPool::Gemini,
            &writers,
            Some(45),
            now_ep,
        ),
        HeadroomCheck::WouldHold(_)
    ));
}

#[test]
fn shadow_headroom_median_write_duration_from_history() {
    let base = env::temp_dir().join(format!(
        "delegate-shadow-median-{}-{}",
        std::process::id(),
        TEMP_HOME_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let state = base.join("state");
    let hdir = state.join("history").join("demo-0123456789ab");
    fs::create_dir_all(&hdir).unwrap();

    let now_ep = iso_epoch("2026-11-27T10:00:00Z").unwrap();
    // Recent writes: 20m (1200s), 50m (3000s), 80m (4800s) -> median 50m.
    // Ignored: read-only 5m (300s), >14d old write 200m (12000s), 0s write.
    let lines = [
        json!({"event":"finish","run":"r1","mode":"write","state":"delivered","finishedAt":"2026-11-26T10:00:00Z","elapsedSeconds":1200}),
        json!({"event":"finish","run":"r2","mode":"write","state":"delivered","finishedAt":"2026-11-25T10:00:00Z","elapsedSeconds":4800}),
        json!({"event":"finish","run":"r3","mode":"write","state":"failed","finishedAt":"2026-11-24T10:00:00Z","elapsedSeconds":3000}),
        json!({"event":"finish","run":"r4","mode":"read","state":"answered","finishedAt":"2026-11-26T12:00:00Z","elapsedSeconds":300}),
        json!({"event":"finish","run":"r5","mode":"write","state":"delivered","finishedAt":"2026-11-01T10:00:00Z","elapsedSeconds":12000}),
        json!({"event":"finish","run":"r6","mode":"write","state":"delivered","finishedAt":"2026-11-26T11:00:00Z","elapsedSeconds":0}),
    ];
    let body = lines
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    fs::write(hdir.join("history.jsonl"), body).unwrap();

    assert_eq!(median_write_duration_mins_in(&state, now_ep), Some(50));

    // Empty state returns None.
    let empty = base.join("empty");
    fs::create_dir_all(&empty).unwrap();
    assert_eq!(median_write_duration_mins_in(&empty, now_ep), None);

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn quota_shadow_reconcile_recall_and_false_positive_rate() {
    let since_ep = iso_epoch("2026-11-24T00:00:00Z").unwrap();
    let truncated_429 = "API Error: 429 RESOURCE_EXHAUSTED: You have exhausted your capacity on this model. Your quota will reset after 2h15m. Please upgrade your subscription or wait for reset (truncated at 200 chars...";
    assert!(
        is_quota_exhausted_error(truncated_429),
        "truncated 200-char 429 RESOURCE_EXHAUSTED error must match is_quota_exhausted_error"
    );

    let events = vec![
        // Run 1: Gemini started + shadow hold at 10:00 -> real 429 at 10:40 (TP hold + predicted failure)
        json!({"seq":1,"at":"2026-11-26T10:00:00Z","run":"run-1","repo":"/r","kind":"started","payload":{"model":"agy/gemini-4-neon","mode":"write"}}),
        json!({"seq":2,"at":"2026-11-26T10:00:01Z","run":"run-1","repo":"/r","kind":"quota_would_hold","payload":{"pool":"gemini","poolLabel":"Gemini","remainingMinutes":30,"requiredMinutes":90,"activeWrites":1,"cacheAgeSeconds":120,"source":"fill"}}),
        json!({"seq":3,"at":"2026-11-26T10:40:00Z","run":"run-1","repo":"/r","kind":"failed","payload":{"error":truncated_429}}),
        // Run 2: Gemini started + shadow hold at 14:00 -> no subsequent Gemini 429 (FP hold)
        json!({"seq":4,"at":"2026-11-26T14:00:00Z","run":"run-2","repo":"/r","kind":"started","payload":{"model":"agy/gemini-4-neon","mode":"write"}}),
        json!({"seq":5,"at":"2026-11-26T14:00:01Z","run":"run-2","repo":"/r","kind":"quota_would_hold","payload":{"pool":"gemini","poolLabel":"Gemini","remainingMinutes":40,"requiredMinutes":90,"activeWrites":1,"cacheAgeSeconds":200,"source":"dag"}}),
        // Run 3: Claude/GPT 429 at 14:20 -> different pool, must NOT match run-2's Gemini hold; counts as missed failure
        json!({"seq":6,"at":"2026-11-26T14:10:00Z","run":"run-3","repo":"/r","kind":"started","payload":{"model":"agy/claude-4-sonnet","mode":"write"}}),
        json!({"seq":7,"at":"2026-11-26T14:20:00Z","run":"run-3","repo":"/r","kind":"failed","payload":{"error":"RESOURCE_EXHAUSTED (code 429): quota reached, resets in 1h"}}),
        // Run 4: Transient rate limit 429 -> must NOT be counted as real quota failure
        json!({"seq":8,"at":"2026-11-26T14:30:00Z","run":"run-4","repo":"/r","kind":"started","payload":{"model":"agy/gemini-4-neon","mode":"write"}}),
        json!({"seq":9,"at":"2026-11-26T14:35:00Z","run":"run-4","repo":"/r","kind":"failed","payload":{"error":"HTTP 429 Too Many Requests: rate limit exceeded, try again in 30s"}}),
        // Run 5: Another Gemini 429 at 20:00 with no prior hold -> missed failure
        json!({"seq":10,"at":"2026-11-26T19:30:00Z","run":"run-5","repo":"/r","kind":"started","payload":{"model":"agy/gemini-4-neon","mode":"write"}}),
        json!({"seq":11,"at":"2026-11-26T20:00:00Z","run":"run-5","repo":"/r","kind":"failed","payload":{"error":"quota_exhausted"}}),
    ];

    let rep = compute_quota_shadow_report(&events, "72h", since_ep, None);
    // Holds: 2 (run-1 TP, run-2 FP) -> FPR = 1/2 = 0.5
    assert_eq!(rep.total_holds, 2);
    assert_eq!(rep.true_positive_holds, 1);
    assert_eq!(rep.false_positive_holds, 1);
    assert!((rep.false_positive_rate.unwrap() - 0.5).abs() < 1e-9);
    // Real quota failures: 3 (run-1 predicted, run-3 missed, run-5 missed; run-4 transient ignored) -> recall = 1/3
    assert_eq!(rep.total_failures, 3);
    assert_eq!(rep.predicted_failures, 1);
    assert_eq!(rep.missed_failures, 2);
    assert!((rep.recall.unwrap() - (1.0 / 3.0)).abs() < 1e-9);

    let j = rep.to_json();
    assert_eq!(j["holds"], 2);
    assert_eq!(j["quotaFailures"], 3);
    assert_eq!(j["predictedFailures"], 1);
    assert_eq!(j["falsePositiveHolds"], 1);

    let human = rep.format_human();
    assert!(human.contains("召回率：33.3%"));
    assert!(human.contains("误报率：50.0%"));

    // Empty events -> None / null / N/A
    let empty = compute_quota_shadow_report(&[], "72h", since_ep, None);
    assert_eq!(empty.recall, None);
    assert_eq!(empty.false_positive_rate, None);
    assert!(empty.to_json()["recall"].is_null());
    assert!(empty.to_json()["falsePositiveRate"].is_null());
    assert!(empty.format_human().contains("N/A"));
}

#[test]
fn parse_delegate_agy_home_pid_strictly_validates_format() {
    assert_eq!(
        parse_delegate_agy_home_pid("delegate-agy-home-12345-0-0123456789abcdef"),
        Some(12345)
    );
    assert_eq!(parse_delegate_agy_home_pid("delegate-agy-home-0-0-0123456789abcdef"), None);
    assert_eq!(parse_delegate_agy_home_pid("delegate-agy-home-12345-0-0123456789ABCDEF"), None);
    assert_eq!(parse_delegate_agy_home_pid("delegate-agy-home-12345-0-0123"), None);
    assert_eq!(parse_delegate_agy_home_pid("delegate-agy-home-abc-0-0123456789abcdef"), None);
    assert_eq!(parse_delegate_agy_home_pid("other-dir-12345-0-0123456789abcdef"), None);
    assert_eq!(
        parse_delegate_agy_home_pid("delegate-agy-home-12345-0-0123456789abcdef-extra"),
        None
    );
}

#[test]
fn cleanup_orphan_agy_homes_only_removes_dead_delegate_dirs() {
    let base = TempHome::create().unwrap();
    let root = &base.path;

    // 1. Dead-pid delegate dir with `.gemini` -> removed
    let dead_gem = root.join("delegate-agy-home-99999999-0-0000000000000001");
    fs::create_dir_all(dead_gem.join(".gemini")).unwrap();
    fs::write(dead_gem.join(".gemini/google_accounts.json"), "{}").unwrap();

    // 2. Dead-pid empty 0700 delegate dir -> removed
    let dead_empty = root.join("delegate-agy-home-99999999-1-0000000000000002");
    fs::create_dir(&dead_empty).unwrap();
    fs::set_permissions(&dead_empty, fs::Permissions::from_mode(0o700)).unwrap();

    // 3. Live-pid delegate dir (current process pid) -> kept
    let live_dir = root.join(format!(
        "delegate-agy-home-{}-2-0000000000000003",
        std::process::id()
    ));
    fs::create_dir_all(live_dir.join(".gemini")).unwrap();

    // 4. Non-delegate dir with `.gemini` -> kept
    let other_dir = root.join("not-delegate-home");
    fs::create_dir_all(other_dir.join(".gemini")).unwrap();

    // 5. Symlink with delegate-like name pointing to real dir -> symlink & target kept
    let target_dir = root.join("victim-dir");
    fs::create_dir_all(target_dir.join(".gemini")).unwrap();
    let sym = root.join("delegate-agy-home-99999999-3-0000000000000004");
    std::os::unix::fs::symlink(&target_dir, &sym).unwrap();

    // 6. Dead-pid delegate-named dir with arbitrary non-delegate file and no `.gemini` -> kept
    let alien_dir = root.join("delegate-agy-home-99999999-4-0000000000000005");
    fs::create_dir(&alien_dir).unwrap();
    fs::set_permissions(&alien_dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(alien_dir.join("user-notes.txt"), "keep me").unwrap();

    let report = cleanup_orphan_agy_homes_in(root);
    assert_eq!(report.removed, 2);
    assert_eq!(report.failed, 0);
    assert!(!dead_gem.exists());
    assert!(!dead_empty.exists());
    assert!(live_dir.is_dir());
    assert!(other_dir.is_dir());
    assert!(fs::symlink_metadata(&sym).is_ok());
    assert!(target_dir.is_dir());
    assert!(alien_dir.is_dir());
}

#[test]
fn format_delegation_and_live_lines_match_verbatim_spec() {
    let snap = json!({
        "mode": "auto",
        "active": "nova",
        "liveSlot": "nova",
        "liveEmail": "nova@example.test",
        "liveEmailMasked": "no***@example.test",
        "autoSwitch": {
            "poolSummary": {
                "gemini": {"selected": "orbit"},
                "claude_gpt": {"selected": "orbit"}
            }
        },
        "runningAgy": [
            {"pid": 1, "account": "orbit"},
            {"pid": 2, "account": "orbit"},
            {"pid": 3, "account": "alpha"}
        ]
    });
    assert_eq!(
        format_delegation_selection_line(&snap),
        "委派选号：auto · Gemini → orbit · Claude/GPT → orbit（在跑 3 个：orbit ×2，alpha ×1）"
    );
    assert_eq!(format_live_login_line(&snap), "主控登录（~/.gemini）：nova");

    let snap_fixed = json!({
        "mode": "fixed",
        "active": "orbit",
        "liveSlot": null,
        "liveEmail": "jzhou@example.test",
        "liveEmailMasked": "jz***@example.test",
        "runningAgy": []
    });
    assert_eq!(
        format_delegation_selection_line(&snap_fixed),
        "委派选号：orbit（固定） · 在跑 0 个"
    );
    assert_eq!(
        format_live_login_line(&snap_fixed),
        "主控登录（~/.gemini）：jz***@example.test"
    );

    let snap_none = json!({"mode": "fixed", "active": null, "liveSlot": null, "liveEmail": ""});
    assert_eq!(format_live_login_line(&snap_none), "主控登录（~/.gemini）：无");
}

#[test]
fn temp_home_core_token_detection_accepts_two_file_minimal_login() {
    let th = TempHome::create().unwrap();
    assert!(!temp_home_has_core_token(&th.path));

    // Non-core file alone is not enough.
    let scope = th.path.join(".config/antigravity/credential-user-scope");
    fs::create_dir_all(scope.parent().unwrap()).unwrap();
    fs::write(&scope, "scope-only").unwrap();
    assert!(!temp_home_has_core_token(&th.path));

    // Empty core token file is not enough.
    let tok = th.path.join(".gemini/antigravity-cli/antigravity-oauth-token");
    fs::create_dir_all(tok.parent().unwrap()).unwrap();
    fs::write(&tok, "").unwrap();
    assert!(!temp_home_has_core_token(&th.path));

    // Non-empty antigravity-cli token satisfies core check (new agy 2-file login).
    fs::write(&tok, r#"{"id_token_email":"danny@example.test","token":{"access_token":"x"}}"#)
        .unwrap();
    assert!(temp_home_has_core_token(&th.path));
}

#[test]
fn agy_login_alias_help_and_unknown_subcommand_error() {
    assert_eq!(command(&["login".into(), "--help".into()]).unwrap(), 0);
    let err = command(&["bogus".into()]).unwrap_err();
    assert!(err.contains("expected: account, login"), "unexpected err: {err}");
}

#[test]
fn unrecognized_model_error_binary_detection_and_real_fixture_parsing() {
    // Real agy 1.5.20 error output verbatim: binary classification only.
    let real_err = concat!(
        "invalid model selection (--model \"gemini-4-neon-high\" --effort \"\"): ",
        "model gemini-4-neon-high is not recognized as a known model or custom model in settings\n",
        "Available models:\n",
        "  Gemini 4 Hydrogen (High)\n",
    );
    assert!(is_unrecognized_model_error(real_err));
    assert!(!is_unrecognized_model_error("quota exceeded for Gemini Models"));
    assert!(!is_unrecognized_model_error("401 UNAUTHENTICATED: Expected OAuth 2 access token"));
    assert!(!is_unrecognized_model_error("connection reset by peer"));
    assert!(!is_unrecognized_model_error(
        "invalid model selection: --effort is not supported for model gemini-4-neon-high"
    ));

    // Shared normalization matches display names and CLI ids identically.
    assert_eq!(
        normalize_agy_model_key("Gemini 4 Hydrogen (High)"),
        normalize_agy_model_key("gemini-4-hydrogen-high")
    );
    assert_eq!(
        normalize_agy_model_key("Gemini 3.8 Flash (High)"),
        normalize_agy_model_key("gemini-3.8-flash-high")
    );
    assert_eq!(
        normalize_agy_model_key("Claude Sonnet 5.5 (High)"),
        normalize_agy_model_key("claude-sonnet-5-5-high")
    );
    assert_eq!(
        normalize_agy_model_key("GPT-OSS 120B (Medium)"),
        normalize_agy_model_key("gpt-oss-120b-medium")
    );

    // Parse real recorded `agy 1.5.20` `agy models` fixture (27 two-column rows).
    let fixture = include_str!("../../../../tests/fixtures/agy-1.5.20/models.txt");
    let parsed = parse_agy_models_output(fixture);
    assert_eq!(parsed.len(), 27);
    assert_eq!(parsed[0].id, "gemini-4-neon-high");
    assert_eq!(parsed[0].name, "Gemini 4 Neon (High)");
    assert!(parsed
        .iter()
        .any(|m| m.id == "gemini-3.8-flash-high" && m.name == "Gemini 3.8 Flash (High)"));
    assert!(parsed
        .iter()
        .any(|m| m.id == "gemini-pro-orchestrator-neon" && m.name == "Orchestrator (Neon)"));

    // Non-two-column lines (JSON events, plain errors) must NOT parse as models.
    assert!(parse_agy_models_output(
        "{\"event\":\"init\",\"conversation_id\":\"c1\"}\nError: timed out waiting for available models\n"
    )
    .is_empty());

    // Also accepts 2+ spaces separator.
    let spaced = parse_agy_models_output("gemini-4-hydrogen-high  Gemini 4 Hydrogen (High)\n");
    assert_eq!(spaced.len(), 1);
    assert_eq!(spaced[0].id, "gemini-4-hydrogen-high");
    assert_eq!(spaced[0].name, "Gemini 4 Hydrogen (High)");

    // Verify attempt_unrecognized_model_error_since respects stderr_offset.
    let base = std::env::temp_dir().join(format!(
        "delegate-unrec-offset-{}-{}",
        std::process::id(),
        now_ns()
    ));
    fs::create_dir_all(&base).unwrap();
    write(base.join("stderr.log"), real_err).unwrap();
    let off = fs::metadata(base.join("stderr.log")).unwrap().len();
    let first = attempt_unrecognized_model_error(&base, 1).expect("attempt 1 detected");
    assert!(first.detail.contains("gemini-4-neon-high"));
    append(base.join("stderr.log"), "HTTP 502 Bad Gateway\n").unwrap();
    assert!(
        attempt_unrecognized_model_error_since(&base, 2, off).is_none(),
        "attempt 2 must ignore attempt 1's unrecognized model stderr"
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn account_model_catalog_cache_record_check_and_preserve_across_refresh() {
    let (_base, root, state_root, _, _state) = setup_two_test_slots();
    let now_ep = iso_epoch("2026-11-29T12:00:00Z").unwrap();

    // No cache yet -> not known missing (keep sticky).
    assert!(!account_known_missing_model_in(
        &state_root,
        "acct-a",
        "agy/gemini-4-neon",
        "high",
        now_ep
    ));

    // Empty catalog -> treated as unknown (never marks any model missing).
    record_account_model_catalog_in(&state_root, "acct-a", &[], Some("1.5.20"), now_ep)
        .unwrap();
    assert!(!account_known_missing_model_in(
        &state_root,
        "acct-a",
        "agy/gemini-4-neon",
        "high",
        now_ep + 10
    ));
    assert!(!acct_known_missing_model(
        &json!({"availableModels": []}),
        "agy/gemini-4-neon",
        "high",
        now_ep + 10
    ));

    // Feed subset of real agy 1.5.20 catalog (without Neon) into cache.
    let non_ultra_models = parse_agy_models_output(concat!(
        "gemini-4-hydrogen-high\tGemini 4 Hydrogen (High)\n",
        "gemini-4-hydrogen-xhigh\tGemini 4 Hydrogen (XHigh)\n",
        "gemini-3.8-flash-high\tGemini 3.8 Flash (High)\n",
        "claude-sonnet-5-5-high\tClaude Sonnet 5.5 (High)\n",
        "gpt-oss-120b-medium\tGPT-OSS 120B (Medium)\n",
        "gemini-pro-orchestrator\tOrchestrator (Carbon)\n",
    ));
    record_account_model_catalog_in(
        &state_root,
        "acct-a",
        &non_ultra_models,
        Some("1.5.20"),
        now_ep,
    )
    .unwrap();

    // Both id and display name are persisted.
    let cached = load_quota_cache_in(&state_root);
    let acct_a = &cached["accounts"]["acct-a"];
    assert_eq!(acct_a["modelCatalog"].as_array().unwrap().len(), 6);
    assert_eq!(acct_a["modelCatalogAgyVersion"], "1.5.20");
    assert_eq!(acct_a["modelCatalog"][0]["id"], "gemini-4-hydrogen-high");
    assert_eq!(acct_a["modelCatalog"][0]["name"], "Gemini 4 Hydrogen (High)");

    // Missing model (`gemini-4-neon` + high) -> detected as missing.
    assert!(account_known_missing_model_in(
        &state_root,
        "acct-a",
        "agy/gemini-4-neon",
        "high",
        now_ep + 60
    ));
    assert!(account_known_missing_model_in(
        &state_root,
        "acct-a",
        "agy/gemini-4-neon-high",
        "",
        now_ep + 60
    ));
    // Present models match by both id and display name.
    assert!(!account_known_missing_model_in(
        &state_root,
        "acct-a",
        "agy/gemini-4-hydrogen",
        "high",
        now_ep + 60
    ));
    assert!(!account_known_missing_model_in(
        &state_root,
        "acct-a",
        "agy/gemini-3.8-flash",
        "high",
        now_ep + 60
    ));
    assert!(!account_known_missing_model_in(
        &state_root,
        "acct-a",
        "agy/gpt-oss-120b",
        "medium",
        now_ep + 60
    ));
    assert!(!account_known_missing_model_in(
        &state_root,
        "acct-a",
        "agy/gemini-pro-orchestrator",
        "",
        now_ep + 60
    ));
    // Stale catalog (> 8h) STILL enforces known-missing (no hard expiry cap!).
    assert_eq!(MODEL_CATALOG_TTL_SECS, 8 * 3600);
    assert!(account_known_missing_model_in(
        &state_root,
        "acct-a",
        "agy/gemini-4-neon",
        "high",
        now_ep + MODEL_CATALOG_TTL_SECS + 3600
    ));

    // Summary JSON exposes families, count, updatedAt, ageSeconds, stale flag.
    let sum_fresh = build_model_catalog_summary_json(acct_a, now_ep + 180).unwrap();
    assert_eq!(sum_fresh["count"], 6);
    assert_eq!(sum_fresh["stale"], false);
    assert_eq!(sum_fresh["ageSeconds"], 180);
    assert_eq!(
        sum_fresh["families"],
        json!([
            "Gemini 4 Hydrogen",
            "Gemini 3.8 Flash",
            "Claude Sonnet 5.5",
            "GPT-OSS 120B",
            "Orchestrator (Carbon)"
        ])
    );
    let sum_stale =
        build_model_catalog_summary_json(acct_a, now_ep + MODEL_CATALOG_TTL_SECS + 10).unwrap();
    assert_eq!(sum_stale["stale"], true);

    // Quota refresh (ok, !ok, and identity_mismatch) must preserve ALL model catalog fields.
    let opts = QuotaRefreshOptions::forced();
    let _ = refresh_quotas_singleflight_in(
        &root,
        &state_root,
        &opts,
        || now_ep + 120,
        |id, email| {
            if id == "acct-a" {
                SlotQuotaFetch {
                    id: id.to_string(),
                    ok: true,
                    identity_mismatch: false,
                    expected_email: email.to_string(),
                    observed_email: email.to_string(),
                    error: None,
                    parsed: ParsedAgyUsage {
                        entries: vec![QuotaPoolEntry {
                            pool: "Gemini Models".into(),
                            window: "fiveHour".into(),
                            window_label: "Five Hour Limit Remaining".into(),
                            remaining_pct: 90.0,
                            reset_at: "2026-11-29T17:00:00Z".into(),
                        }],
                        unknown_lines: vec![],
                    },
                    refreshed_creds: 0,
                }
            } else {
                SlotQuotaFetch::error_result(id, email, "network timeout".into())
            }
        },
    )
    .unwrap();
    let after_q = load_quota_cache_in(&state_root);
    assert_eq!(after_q["accounts"]["acct-a"]["modelCatalogAgyVersion"], "1.5.20");
    assert_eq!(after_q["accounts"]["acct-a"]["modelCatalog"].as_array().unwrap().len(), 6);
    assert!(account_known_missing_model_in(
        &state_root,
        "acct-a",
        "agy/gemini-4-neon",
        "high",
        now_ep + 120
    ));

    // Failed & identity mismatch quota refreshes also preserve model catalog.
    let _ = refresh_quotas_singleflight_in(
        &root,
        &state_root,
        &opts,
        || now_ep + 180,
        |id, email| SlotQuotaFetch::error_result(id, email, "timeout".into()),
    )
    .unwrap();
    assert!(account_known_missing_model_in(
        &state_root,
        "acct-a",
        "agy/gemini-4-neon",
        "high",
        now_ep + 180
    ));

    let _ = refresh_quotas_singleflight_in(
        &root,
        &state_root,
        &opts,
        || now_ep + 240,
        |id, email| SlotQuotaFetch::mismatch_result(id, email, "other@example.test".into()),
    )
    .unwrap();
    assert!(account_known_missing_model_in(
        &state_root,
        "acct-a",
        "agy/gemini-4-neon",
        "high",
        now_ep + 240
    ));
}

#[test]
fn model_catalog_lifecycle_missing_stale_version_change_and_runtime_invalidation() {
    let (_base, root, state_root, _, _state) = setup_two_test_slots();
    let t0 = iso_epoch("2026-11-29T12:00:00Z").unwrap();
    let ultra = parse_agy_models_output(include_str!("../../../../tests/fixtures/agy-1.5.20/models.txt"));
    let non_ultra = parse_agy_models_output(
        "gemini-4-hydrogen-high\tGemini 4 Hydrogen (High)\ngemini-3.8-flash-high\tGemini 3.8 Flash (High)\n",
    );

    // 1. Missing cache -> sync fetches both slots; no background refresh needed.
    let fetched = std::sync::Mutex::new(Vec::<String>::new());
    let mut bg_count = 0usize;
    let (c1, bg1) = ensure_model_catalogs_ready_in(
        &root,
        &state_root,
        Some("1.5.20"),
        || t0,
        |id, _email| {
            fetched.lock().unwrap().push(id.to_string());
            SlotModelsFetch {
                id: id.to_string(),
                ok: true,
                identity_mismatch: false,
                error: None,
                models: if id == "acct-a" { non_ultra.clone() } else { ultra.clone() },
                refreshed_creds: 0,
            }
        },
        || bg_count += 1,
    );
    assert!(!bg1);
    assert_eq!(bg_count, 0);
    assert_eq!(fetched.lock().unwrap().len(), 2);
    assert_eq!(c1["accounts"]["acct-a"]["modelCatalogAgyVersion"], "1.5.20");
    assert!(acct_known_missing_model(&c1["accounts"]["acct-a"], "agy/gemini-4-neon", "high", t0));
    assert!(!acct_known_missing_model(&c1["accounts"]["acct-b"], "agy/gemini-4-neon", "high", t0));

    // 2. Fresh cache (< 8h, same version) -> 0 sync fetches, 0 bg refreshes.
    fetched.lock().unwrap().clear();
    let (_, bg2) = ensure_model_catalogs_ready_in(
        &root,
        &state_root,
        Some("1.5.20"),
        || t0 + 3600,
        |id, _email| {
            fetched.lock().unwrap().push(id.to_string());
            SlotModelsFetch::error_result(id, "should not run".into())
        },
        || bg_count += 1,
    );
    assert!(!bg2);
    assert_eq!(bg_count, 0);
    assert!(fetched.lock().unwrap().is_empty());

    // 3. Stale cache (>= 8h, same version) -> 0 sync fetches, triggers bg refresh, keeps old catalog!
    let (c3, bg3) = ensure_model_catalogs_ready_in(
        &root,
        &state_root,
        Some("1.5.20"),
        || t0 + MODEL_CATALOG_TTL_SECS + 60,
        |id, _email| {
            fetched.lock().unwrap().push(id.to_string());
            SlotModelsFetch::error_result(id, "must not block hot path".into())
        },
        || bg_count += 1,
    );
    assert!(bg3, "stale catalog must trigger background refresh");
    assert_eq!(bg_count, 1);
    assert!(fetched.lock().unwrap().is_empty(), "stale catalog must NOT block sync path");
    assert!(acct_known_missing_model(
        &c3["accounts"]["acct-a"],
        "agy/gemini-4-neon",
        "high",
        t0 + MODEL_CATALOG_TTL_SECS + 60
    ));

    // 4. agy version change (1.5.20 -> 1.5.21) -> invalidates all slots and sync re-fetches!
    let (c4, bg4) = ensure_model_catalogs_ready_in(
        &root,
        &state_root,
        Some("1.5.21"),
        || t0 + 120,
        |id, _email| {
            fetched.lock().unwrap().push(id.to_string());
            SlotModelsFetch {
                id: id.to_string(),
                ok: true,
                identity_mismatch: false,
                error: None,
                models: ultra.clone(),
                refreshed_creds: 0,
            }
        },
        || bg_count += 1,
    );
    assert!(!bg4);
    assert_eq!(fetched.lock().unwrap().len(), 2);
    assert_eq!(c4["accounts"]["acct-a"]["modelCatalogAgyVersion"], "1.5.21");
    assert!(!acct_known_missing_model(&c4["accounts"]["acct-a"], "agy/gemini-4-neon", "high", t0 + 120));

    // 5. Runtime invalidation on acct-a when agy models succeeds with non-ultra list.
    fetched.lock().unwrap().clear();
    let c5 = invalidate_and_refresh_slot_model_catalog_in(
        &root,
        &state_root,
        "acct-a",
        "gemini-4-neon-high",
        Some("1.5.21"),
        || t0 + 180,
        |id, _email| {
            fetched.lock().unwrap().push(id.to_string());
            SlotModelsFetch {
                id: id.to_string(),
                ok: true,
                identity_mismatch: false,
                error: None,
                models: non_ultra.clone(),
                refreshed_creds: 0,
            }
        },
    )
    .unwrap();
    assert_eq!(*fetched.lock().unwrap(), vec!["acct-a".to_string()]);
    assert!(acct_known_missing_model(&c5["accounts"]["acct-a"], "agy/gemini-4-neon", "high", t0 + 180));
    assert!(!acct_known_missing_model(&c5["accounts"]["acct-b"], "agy/gemini-4-neon", "high", t0 + 180));

    // 6. Runtime invalidation when agy models FAILS (offline): preserves old catalog, records
    // diagnostic error, AND records rejected model in unsupportedModels!
    let c6 = invalidate_and_refresh_slot_model_catalog_in(
        &root,
        &state_root,
        "acct-b",
        "gemini-4-neon-high",
        Some("1.5.21"),
        || t0 + 240,
        |id, _email| SlotModelsFetch::error_result(id, "agy models timed out after 10s".into()),
    )
    .unwrap();
    assert_eq!(
        c6["accounts"]["acct-b"]["modelCatalog"].as_array().unwrap().len(),
        27,
        "old catalog must be preserved on fetch failure"
    );
    assert!(s(&c6["accounts"]["acct-b"], "modelCatalogLastError").contains("timed out"));
    assert!(
        acct_known_missing_model(&c6["accounts"]["acct-b"], "agy/gemini-4-neon", "high", t0 + 240),
        "failed runtime re-fetch must still mark rejected model unsupported"
    );
}

#[test]
fn fetch_models_for_slot_uses_clean_temp_home_and_writes_back_refreshed_token() {
    let (base, root, real_home, _, _state) = setup_two_test_slots();
    // Put a sentinel file in real_home to prove clean TempHome has NO symlinks to real HOME.
    fs::write(real_home.join(".bashrc"), "# real home sentinel\n").unwrap();

    let fake_agy = base.path.join("fake-agy-models.py");
    let probe_log = base.path.join("models-home-check.json");
    let fixture = include_str!("../../../../tests/fixtures/agy-1.5.20/models.txt");
    let script = format!(
        "#!/usr/bin/env python3\n\
         import json, os, sys\n\
         from pathlib import Path\n\
         home = Path(os.environ['HOME'])\n\
         symlinks = [str(p) for p in home.rglob('*') if p.is_symlink()]\n\
         tok_p = home / '.gemini/antigravity-cli/antigravity-oauth-token'\n\
         doc = json.loads(tok_p.read_text())\n\
         doc['token']['access_token'] = 'AT-MODELS-REFRESHED'\n\
         doc['token']['expiry'] = '2099-12-31T23:59:59Z'\n\
         tok_p.write_text(json.dumps(doc))\n\
         Path({probe_log:?}).write_text(json.dumps({{'home': str(home), 'symlinks': symlinks, 'argv': sys.argv[1:]}}))\n\
         sys.stderr.write('Fetching available models...\\n')\n\
         sys.stdout.write({fixture:?})\n"
    );
    fs::write(&fake_agy, script).unwrap();
    fs::set_permissions(&fake_agy, fs::Permissions::from_mode(0o755)).unwrap();

    let res = fetch_models_for_slot(
        &fake_agy,
        &real_home,
        &root,
        "acct-a",
        "a@example.test",
        15,
    );
    assert!(res.ok, "fetch failed: {:?}", res.error);
    assert!(!res.identity_mismatch);
    assert_eq!(res.models.len(), 27);
    assert_eq!(res.refreshed_creds, 1);

    // Verify TempHome had ZERO symlinks, was NOT real_home, and was deleted after drop.
    let check: Value = serde_json::from_str(&fs::read_to_string(&probe_log).unwrap()).unwrap();
    assert_eq!(check["argv"], json!(["models"]));
    assert_eq!(check["symlinks"], json!([]), "clean TempHome must not contain any symlinks");
    let used_home = PathBuf::from(s(&check, "home"));
    assert_ne!(used_home, real_home);
    assert!(!used_home.exists(), "TempHome must be cleaned up on drop");

    // Verify refreshed token was merged back into acct-a slot with 0600 permissions.
    let slot_tok = slot_dir(&root, "acct-a").join("antigravity-cli-oauth-token");
    let saved: Value = serde_json::from_str(&fs::read_to_string(&slot_tok).unwrap()).unwrap();
    assert_eq!(saved["token"]["access_token"], "AT-MODELS-REFRESHED");
    assert_eq!(fs::metadata(&slot_tok).unwrap().permissions().mode() & 0o777, 0o600);
}

#[test]
fn select_account_and_preflight_exclude_missing_and_reject_when_all_lack_model() {
    let (_base, root, _state_root, _, mut state) = setup_two_test_slots();
    let now_ep = iso_epoch("2026-11-29T12:00:00Z").unwrap();
    let cfg = enabled_cfg();
    let mut q = mk_pool_quota(now_ep, (95.0, 95.0), (80.0, 80.0), "2026-11-29T17:00:00Z");

    // acct-a (higher quota, active) lacks Neon; acct-b has Neon.
    q["accounts"]["acct-a"]["modelCatalog"] = json!([
        {"id": "gemini-4-hydrogen-high", "name": "Gemini 4 Hydrogen (High)"},
        {"id": "gemini-3.8-flash-high", "name": "Gemini 3.8 Flash (High)"}
    ]);
    q["accounts"]["acct-a"]["modelCatalogUpdatedEpoch"] = json!(now_ep - 180);
    q["accounts"]["acct-a"]["modelCatalogUpdatedAt"] = json!("2026-11-29T11:57:00Z");
    q["accounts"]["acct-b"]["modelCatalog"] = json!([
        {"id": "gemini-4-neon-high", "name": "Gemini 4 Neon (High)"},
        {"id": "gemini-4-hydrogen-high", "name": "Gemini 4 Hydrogen (High)"}
    ]);
    q["accounts"]["acct-b"]["modelCatalogUpdatedEpoch"] = json!(now_ep - 180);
    q["accounts"]["acct-b"]["modelCatalogUpdatedAt"] = json!("2026-11-29T11:57:00Z");

    // Auto mode: excludes acct-a and picks acct-b even though acct-a is active with higher quota.
    state["mode"] = json!("auto");
    let dec = select_account_for_new_session_in(
        &root,
        &state,
        &q,
        &BTreeMap::new(),
        &BTreeMap::new(),
        "agy/gemini-4-neon",
        "high",
        true,
        &cfg,
        now_ep,
    );
    assert_eq!(dec.selected_id.as_deref(), Some("acct-b"));
    assert!(dec.switched.is_some());
    assert!(dec.reason.contains("acct-a 不含 gemini-4-neon-high"));
    assert!(preflight_agy_model_catalog_check_in(
        &root,
        &state,
        &q,
        "agy/gemini-4-neon",
        "high",
        None,
        now_ep
    )
    .is_ok());

    // Fixed mode on acct-a: rejects and tells user acct-b has it.
    state["mode"] = json!("fixed");
    state["active"] = json!("acct-a");
    let fixed_err = preflight_agy_model_catalog_check_in(
        &root,
        &state,
        &q,
        "agy/gemini-4-neon",
        "high",
        None,
        now_ep,
    )
    .unwrap_err();
    assert!(fixed_err.contains("acct-a"), "err={fixed_err}");
    assert!(fixed_err.contains("acct-b"), "err={fixed_err}");
    assert!(fixed_err.contains("Gemini 4 Hydrogen"), "err={fixed_err}");

    // When ALL accounts lack Neon: rejects in both auto and fixed mode, listing each account's catalog.
    q["accounts"]["acct-b"]["modelCatalog"] = json!([
        {"id": "claude-sonnet-5-5-high", "name": "Claude Sonnet 5.5 (High)"}
    ]);
    state["mode"] = json!("auto");
    let all_err = preflight_agy_model_catalog_check_in(
        &root,
        &state,
        &q,
        "agy/gemini-4-neon",
        "high",
        None,
        now_ep,
    )
    .unwrap_err();
    assert!(all_err.contains("没有 agy 账号支持所选模型 gemini-4-neon-high"), "err={all_err}");
    assert!(all_err.contains("acct-a") && all_err.contains("Gemini 4 Hydrogen"), "err={all_err}");
    assert!(all_err.contains("acct-b") && all_err.contains("Claude Sonnet 5.5"), "err={all_err}");
    let dec_none = select_account_for_new_session_in(
        &root,
        &state,
        &q,
        &BTreeMap::new(),
        &BTreeMap::new(),
        "agy/gemini-4-neon",
        "high",
        true,
        &cfg,
        now_ep,
    );
    assert_eq!(dec_none.selected_id, None);
}

#[test]
fn resolve_agy_bin_bypasses_local_wrapper_but_honors_path_override() {
    let base = TempHome::create().unwrap();
    let fake_home = base.path.join("home");
    let local_bin = fake_home.join(".local/bin");
    let local_libexec = fake_home.join(".local/libexec");
    let override_bin = base.path.join("override-bin");
    fs::create_dir_all(&local_bin).unwrap();
    fs::create_dir_all(&local_libexec).unwrap();
    fs::create_dir_all(&override_bin).unwrap();

    let wrapper = local_bin.join("agy");
    let real_bin = local_libexec.join("agy");
    let custom_bin = override_bin.join("agy");
    fs::write(&wrapper, "#!/bin/sh\nexec \"$HOME/.local/libexec/agy\" \"$@\"\n").unwrap();
    fs::write(&real_bin, "#!/bin/sh\necho real\n").unwrap();
    fs::write(&custom_bin, "#!/bin/sh\necho custom\n").unwrap();
    for p in [&wrapper, &real_bin, &custom_bin] {
        fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
    }

    // Default PATH hitting ~/.local/bin/agy wrapper -> resolves to ~/.local/libexec/agy.
    let path_default = env::join_paths([&local_bin]).unwrap();
    assert_eq!(
        resolve_agy_bin_in(None, None, Some(&path_default), &fake_home).unwrap(),
        real_bin
    );

    // PATH with an explicit custom agy ahead of ~/.local/bin -> honors custom agy.
    let path_override = env::join_paths([&override_bin, &local_bin]).unwrap();
    assert_eq!(
        resolve_agy_bin_in(None, None, Some(&path_override), &fake_home).unwrap(),
        custom_bin
    );

    // Empty PATH -> falls back to ~/.local/libexec/agy.
    assert_eq!(
        resolve_agy_bin_in(None, None, None, &fake_home).unwrap(),
        real_bin
    );
}

#[test]
fn pick_report_with_real_1520_catalog_handles_alias_thinking_and_bare_model() {
    let (_base, root, _state_root, _, mut state) = setup_two_test_slots();
    let now_ep = iso_epoch("2026-11-29T12:00:00Z").unwrap();
    let cfg = enabled_cfg();
    state["mode"] = json!("auto");
    state["active"] = json!("acct-a");

    // Resolve alias + thinking precedence (repo overrides user, alias thinking overrides top-level).
    let user_cfg = json!({
        "thinking": "medium",
        "models": {
            "neon": {"model": "agy/gemini-4-neon", "thinking": "high"},
            "flash": "agy/gemini-3.8-flash",
        }
    });
    let repo_cfg = json!({
        "models": {
            "neon": {"model": "agy/gemini-4-neon", "thinking": "xhigh"}
        }
    });
    assert_eq!(
        resolve_pick_model_alias_from_docs("neon", Some(&repo_cfg), Some(&user_cfg)),
        ("agy/gemini-4-neon".to_string(), Some("xhigh".to_string()))
    );
    assert_eq!(
        resolve_pick_model_alias_from_docs("neon", None, Some(&user_cfg)),
        ("agy/gemini-4-neon".to_string(), Some("high".to_string()))
    );
    assert_eq!(
        resolve_pick_model_alias_from_docs("flash", None, Some(&user_cfg)),
        ("agy/gemini-3.8-flash".to_string(), Some("medium".to_string()))
    );
    assert_eq!(
        resolve_pick_model_alias_from_docs("agy/gemini-4-neon", None, None),
        ("agy/gemini-4-neon".to_string(), None)
    );

    // Populate acct-b with the REAL recorded agy 1.5.20 27-line fixture (effort-suffixed only,
    // NO bare `gemini-4-neon`), and acct-a (higher quota, active) with a non-Ultra subset.
    let real_ultra = parse_agy_models_output(include_str!("../../../../tests/fixtures/agy-1.5.20/models.txt"));
    assert!(!real_ultra.iter().any(|m| m.id == "gemini-4-neon"));
    let non_ultra = parse_agy_models_output(concat!(
        "gemini-4-hydrogen-high\tGemini 4 Hydrogen (High)\n",
        "gemini-3.8-flash-high\tGemini 3.8 Flash (High)\n",
        "claude-sonnet-5-5-high\tClaude Sonnet 5.5 (High)\n",
    ));

    let mut q = mk_pool_quota(now_ep, (95.0, 95.0), (80.0, 80.0), "2026-11-29T17:00:00Z");
    apply_model_catalog_success_to_acct(&mut q["accounts"]["acct-a"], &non_ultra, Some("1.5.20"), None, now_ep);
    apply_model_catalog_success_to_acct(&mut q["accounts"]["acct-b"], &real_ultra, Some("1.5.20"), None, now_ep);

    // 1. Explicit/alias thinking ("high") -> excludes acct-a, picks acct-b.
    let rep_high = build_pick_report_with_thinking_in(
        &root,
        &state,
        &q,
        &BTreeMap::new(),
        &BTreeMap::new(),
        Some("neon"),
        Some("agy/gemini-4-neon"),
        Some("high"),
        &cfg,
        now_ep,
    );
    assert_eq!(rep_high["selected"], "acct-b");
    assert_eq!(rep_high["thinking"], "high");
    assert_eq!(rep_high["effectiveModel"], "gemini-4-neon-high");

    // 2. Bare model without thinking ("agy/gemini-4-neon", None) -> matches effort variants on
    //    acct-b and excludes acct-a (must NOT falsely return selected=null!).
    let rep_bare = build_pick_report_with_thinking_in(
        &root,
        &state,
        &q,
        &BTreeMap::new(),
        &BTreeMap::new(),
        Some("agy/gemini-4-neon"),
        Some("agy/gemini-4-neon"),
        None,
        &cfg,
        now_ep,
    );
    assert_eq!(rep_bare["selected"], "acct-b");

    // 3. Explicit effort that truly does NOT exist in 1.5.20 (`gemini-3.8-flash` + `xhigh`)
    //    still enforces exact matching -> selected=null.
    let rep_exact_missing = build_pick_report_with_thinking_in(
        &root,
        &state,
        &q,
        &BTreeMap::new(),
        &BTreeMap::new(),
        Some("agy/gemini-3.8-flash"),
        Some("agy/gemini-3.8-flash"),
        Some("xhigh"),
        &cfg,
        now_ep,
    );
    assert!(rep_exact_missing["selected"].is_null());

    // 4. When acct-a also has the real 1.5.20 Ultra catalog -> keeps active acct-a (higher quota).
    apply_model_catalog_success_to_acct(&mut q["accounts"]["acct-a"], &real_ultra, Some("1.5.20"), None, now_ep);
    let rep_both = build_pick_report_with_thinking_in(
        &root,
        &state,
        &q,
        &BTreeMap::new(),
        &BTreeMap::new(),
        Some("agy/gemini-4-neon"),
        Some("agy/gemini-4-neon"),
        None,
        &cfg,
        now_ep,
    );
    assert_eq!(rep_both["selected"], "acct-a");
}

#[test]
fn cached_version_with_tracks_explicit_bin_independently() {
    let base = TempHome::create().unwrap();
    let bin_a = base.path.join("agy-a");
    let bin_b = base.path.join("agy-b");
    let cache = base.path.join("ver-cache.json");
    fs::write(&bin_a, "#!/bin/sh\necho 1.5.20\n").unwrap();
    fs::write(&bin_b, "#!/bin/sh\necho 1.5.99\n").unwrap();
    fs::set_permissions(&bin_a, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&bin_b, fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(crate::agy::cached_version_with(&bin_a, &cache).as_deref(), Some("1.5.20"));
    assert_eq!(crate::agy::cached_version_with(&bin_b, &cache).as_deref(), Some("1.5.99"));
}

#[test]
fn select_account_for_missing_model_and_format_switch_line() {
    let (_base, root, _state_root, _, mut state) = setup_two_test_slots();
    let now_ep = iso_epoch("2026-11-29T12:00:00Z").unwrap();
    let cfg = enabled_cfg();
    let mut q = mk_pool_quota(now_ep, (90.0, 90.0), (80.0, 80.0), "2026-11-29T17:00:00Z");
    q["accounts"]["acct-a"]["availableModels"] = json!(["gemini-3-pro-high"]);
    q["accounts"]["acct-a"]["modelCatalogUpdatedEpoch"] = json!(now_ep);

    // Fixed mode with active == acct-b != acct-a -> switches to acct-b.
    state["mode"] = json!("fixed");
    state["active"] = json!("acct-b");
    assert_eq!(
        select_account_for_missing_model_in(
            &root,
            &state,
            &q,
            &BTreeMap::new(),
            &BTreeMap::new(),
            "acct-a",
            "agy/gemini-4-neon",
            "high",
            &cfg,
            now_ep,
        )
        .as_deref(),
        Some("acct-b")
    );

    // Fixed mode with active == acct-a (same as missing sticky slot) -> None (respect fixed slot).
    state["active"] = json!("acct-a");
    assert_eq!(
        select_account_for_missing_model_in(
            &root,
            &state,
            &q,
            &BTreeMap::new(),
            &BTreeMap::new(),
            "acct-a",
            "agy/gemini-4-neon",
            "high",
            &cfg,
            now_ep,
        ),
        None
    );

    // Auto mode with poolCurrent still on acct-a -> excludes acct-a and selects acct-b.
    state["mode"] = json!("auto");
    let mut pool_cur = BTreeMap::new();
    pool_cur.insert(QuotaPool::Gemini, "acct-a".to_string());
    assert_eq!(
        select_account_for_missing_model_in(
            &root,
            &state,
            &q,
            &pool_cur,
            &BTreeMap::new(),
            "acct-a",
            "agy/gemini-4-neon",
            "high",
            &cfg,
            now_ep,
        )
        .as_deref(),
        Some("acct-b")
    );

    // If acct-b is ALSO known missing the model -> None.
    q["accounts"]["acct-b"]["availableModels"] = json!(["gemini-3-flash"]);
    q["accounts"]["acct-b"]["modelCatalogUpdatedEpoch"] = json!(now_ep);
    assert_eq!(
        select_account_for_missing_model_in(
            &root,
            &state,
            &q,
            &pool_cur,
            &BTreeMap::new(),
            "acct-a",
            "agy/gemini-4-neon",
            "high",
            &cfg,
            now_ep,
        ),
        None
    );

    // Display formatting for kind == "model_missing".
    let line = format_account_switch_line(
        &json!({
            "kind": "model_missing",
            "from": "acct-a",
            "to": "acct-b",
            "model": "gemini-4-neon-high",
            "reason": "原账号 acct-a 不含 gemini-4-neon-high，已换到 acct-b 开新会话"
        }),
        false,
    )
    .unwrap();
    assert_eq!(line, "原账号 acct-a 不含 gemini-4-neon-high，已换到 acct-b 开新会话");
}

#[test]
fn cred_overlay_fails_closed_without_slot_or_core_token() {
    let base = TempHome::create().unwrap();
    let real_home = base.path.join("home");
    let real_cfg = real_home.join(".config");
    let root = real_cfg.join("delegate/agy-accounts");
    fs::create_dir_all(&root).unwrap();

    // 1. No active slot configured -> fail closed with actionable hint.
    save_state(
        &root,
        &json!({"schemaVersion": SCHEMA_VERSION, "active": null, "accounts": {}}),
    )
    .unwrap();
    let err1 = match AgyCredOverlay::prepare_active_for(&root, &real_home, &real_cfg) {
        Ok(_) => panic!("expected fail-closed error when no active slot"),
        Err(e) => e,
    };
    assert!(
        err1.contains("delegate agy account add"),
        "expected actionable add hint, got: {err1}"
    );

    // 2. Active slot exists in accounts.json but lacks core token file -> fail closed.
    ensure_dir_mode(&slot_dir(&root, "empty-slot"), 0o700).unwrap();
    save_state(
        &root,
        &json!({
            "schemaVersion": SCHEMA_VERSION,
            "active": "empty-slot",
            "accounts": {"empty-slot": {"id": "empty-slot", "email": "empty@example.test"}}
        }),
    )
    .unwrap();
    let err2 = match AgyCredOverlay::prepare_active_for(&root, &real_home, &real_cfg) {
        Ok(_) => panic!("expected fail-closed error when core token missing"),
        Err(e) => e,
    };
    assert!(
        err2.contains("delegate agy account add"),
        "expected actionable add hint, got: {err2}"
    );
}

#[test]
fn slot_writeback_respects_login_gen_refresh_token_merge_and_strict_expiry() {
    let base = TempHome::create().unwrap();
    let real_home = base.path.join("home");
    let real_cfg = real_home.join(".config");
    let root = real_cfg.join("delegate/agy-accounts");
    fs::create_dir_all(real_home.join(".gemini/antigravity-cli")).unwrap();

    let alpha_slot = slot_dir(&root, "alpha");
    ensure_dir_mode(&alpha_slot, 0o700).unwrap();
    let v1 = make_test_token_json("alpha@example.test", "ALPHA-V1", "2026-11-25T10:00:00Z");
    write_secret_0600(&alpha_slot.join("antigravity-cli-oauth-token"), &v1, true).unwrap();
    save_state(
        &root,
        &json!({
            "schemaVersion": SCHEMA_VERSION,
            "active": "alpha",
            "accounts": {
                "alpha": {"id": "alpha", "email": "alpha@example.test", "loginGen": 1}
            }
        }),
    )
    .unwrap();

    // 1. Same expiry (new_exp == old_exp) must NOT overwrite even when access_token differs.
    let (_, mut ov_same_exp) =
        AgyCredOverlay::prepare_active_for(&root, &real_home, &real_cfg).unwrap();
    let same_tok = ov_same_exp
        .as_ref()
        .unwrap()
        .overlay_home()
        .join(".gemini/antigravity-cli/antigravity-oauth-token");
    fs::write(
        &same_tok,
        make_test_token_json("alpha@example.test", "ALPHA-SAME-EXP", "2026-11-25T10:00:00Z"),
    )
    .unwrap();
    assert_eq!(ov_same_exp.as_mut().unwrap().finish(), 0);
    drop(ov_same_exp);
    let after_same: Value = serde_json::from_slice(
        &fs::read(alpha_slot.join("antigravity-cli-oauth-token")).unwrap(),
    )
    .unwrap();
    assert_eq!(after_same["token"]["access_token"], "ALPHA-V1");

    // 2. Refresh missing refresh_token preserves existing slot's refresh_token when merging!
    let (_, mut ov_merge) =
        AgyCredOverlay::prepare_active_for(&root, &real_home, &real_cfg).unwrap();
    let merge_tok = ov_merge
        .as_ref()
        .unwrap()
        .overlay_home()
        .join(".gemini/antigravity-cli/antigravity-oauth-token");
    fs::write(
        &merge_tok,
        serde_json::to_vec_pretty(&json!({
            "auth_method": "consumer",
            "id_token_email": "alpha@example.test",
            "token": {
                "access_token": "ALPHA-V2-MERGED",
                "refresh_token": "",
                "expiry": "2026-11-25T11:00:00Z",
                "token_type": "Bearer"
            }
        }))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(ov_merge.as_mut().unwrap().finish(), 1);
    drop(ov_merge);
    let after_merge: Value = serde_json::from_slice(
        &fs::read(alpha_slot.join("antigravity-cli-oauth-token")).unwrap(),
    )
    .unwrap();
    assert_eq!(after_merge["token"]["access_token"], "ALPHA-V2-MERGED");
    assert_eq!(
        after_merge["token"]["refresh_token"], "REF-ALPHA-V1",
        "existing slot refresh_token must be preserved when refresh omits it"
    );

    // 3. Missing refresh_token into a brand-new slot file (no existing refresh_token) is rejected.
    let cli_cf = CRED_FILES
        .iter()
        .find(|c| c.slot_name == "antigravity-cli-oauth-token")
        .unwrap();
    let missing_ref_bytes = serde_json::to_vec_pretty(&json!({
        "auth_method": "consumer",
        "id_token_email": "alpha@example.test",
        "token": {
            "access_token": "ONLY-ACCESS",
            "expiry": "2026-11-25T12:00:00Z",
            "token_type": "Bearer"
        }
    }))
    .unwrap();
    assert!(
        prepare_slot_file_writeback(
            cli_cf,
            &alpha_slot.join("nonexistent-core-file"),
            &missing_ref_bytes,
            "alpha@example.test"
        )
        .is_none()
    );

    // 4. Login generation change while overlay is running aborts writeback completely!
    let (_, mut ov_stale_gen) =
        AgyCredOverlay::prepare_active_for(&root, &real_home, &real_cfg).unwrap();
    // Simulate reauth / login bumping loginGen to 2 and writing fresh token to slot.
    let v_reauth =
        make_test_token_json("alpha@example.test", "ALPHA-REAUTH", "2026-11-25T12:00:00Z");
    write_secret_0600(&alpha_slot.join("antigravity-cli-oauth-token"), &v_reauth, true)
        .unwrap();
    save_state(
        &root,
        &json!({
            "schemaVersion": SCHEMA_VERSION,
            "active": "alpha",
            "accounts": {
                "alpha": {"id": "alpha", "email": "alpha@example.test", "loginGen": 2}
            }
        }),
    )
    .unwrap();
    // Stale overlay writes an even newer expiry token, but its login_gen is 1 != 2 -> MUST abort!
    let stale_tok = ov_stale_gen
        .as_ref()
        .unwrap()
        .overlay_home()
        .join(".gemini/antigravity-cli/antigravity-oauth-token");
    fs::write(
        &stale_tok,
        make_test_token_json("alpha@example.test", "ALPHA-STALE-OLD-GEN", "2026-11-25T23:00:00Z"),
    )
    .unwrap();
    assert_eq!(ov_stale_gen.as_mut().unwrap().finish(), 0);
    drop(ov_stale_gen);
    let after_gen: Value = serde_json::from_slice(
        &fs::read(alpha_slot.join("antigravity-cli-oauth-token")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        after_gen["token"]["access_token"], "ALPHA-REAUTH",
        "stale session must NOT overwrite re-authenticated slot token"
    );
}

#[test]
fn mask_email_and_bare_agy_error_format_match_spec() {
    assert_eq!(mask_email("alice@example.test"), "al***@example.test");
    assert_eq!(mask_email("a@example.test"), "a***@example.test");
    assert_eq!(mask_email(""), "");

    let p1 = RunningAgy {
        pid: 12345,
        delegate_run: None,
        run_name: None,
        role: None,
        round: None,
        repo: None,
        tier: None,
        mode: None,
        account: None,
        is_overlay: false,
        started_epoch: None,
        cmdline: "agy".into(),
    };
    assert_eq!(
        format_bare_agy_running_error(std::slice::from_ref(&p1)),
        "本机 agy 正在运行：pid 12345（??:?? 启动）。它刷新令牌时会把登录写回原账号，请先退出它；确需继续用 --force。"
    );
    let mut p2 = p1.clone();
    p2.pid = 67890;
    assert_eq!(
        format_bare_agy_running_error(&[p1, p2]),
        "本机 agy 正在运行：pid 12345（??:?? 启动）、pid 67890（??:?? 启动）。它刷新令牌时会把登录写回原账号，请先退出它；确需继续用 --force。"
    );
}

#[test]
fn sanitize_error_for_storage_redacts_tokens_and_emails() {
    let raw = "HTTP 401 Unauthorized: invalid_grant for alice.smith@example.com Bearer ya29.SECRET_ACCESS_123 refresh_token=1//SECRET_REF_456 jwt=eyJhbGciOiJSUzI1NiJ9.payload.sig";
    let clean = sanitize_error_for_storage(raw);
    assert!(is_auth_failure_error(&clean), "must remain recognizable as auth failure: {clean}");
    assert!(!clean.contains("alice.smith@example.com"), "leaked email: {clean}");
    assert!(!clean.contains("ya29.SECRET_ACCESS_123"), "leaked access token: {clean}");
    assert!(!clean.contains("1//SECRET_REF_456"), "leaked refresh token: {clean}");
    assert!(!clean.contains("eyJhbGciOiJSUzI1NiJ9"), "leaked jwt: {clean}");
    assert!(clean.contains("[redacted]"), "expected redaction marker: {clean}");
    assert!(clean.contains("[redacted-email]"), "expected email redaction: {clean}");
}

#[test]
fn backup_keepalive_refreshes_idle_slot_writes_token_respects_login_gen_and_marks_401() {
    let base = TempHome::create().unwrap();
    let root = base.path.join("agy-accounts");
    let state_root = base.path.join("state");
    fs::create_dir_all(&state_root).unwrap();

    let primary_slot = slot_dir(&root, "primary");
    let backup_slot = slot_dir(&root, "guimondbuchinsky");
    ensure_dir_mode(&primary_slot, 0o700).unwrap();
    ensure_dir_mode(&backup_slot, 0o700).unwrap();
    write_secret_0600(
        &primary_slot.join("antigravity-cli-oauth-token"),
        &make_test_token_json("primary@example.test", "PRI-V1", "2026-11-25T10:00:00Z"),
        true,
    )
    .unwrap();
    write_secret_0600(
        &backup_slot.join("antigravity-cli-oauth-token"),
        &make_test_token_json("backup@example.test", "BKP-V1", "2026-11-25T10:00:00Z"),
        true,
    )
    .unwrap();
    save_state(
        &root,
        &json!({
            "schemaVersion": SCHEMA_VERSION,
            "active": "primary",
            "mode": "auto",
            "accounts": {
                "primary": {"id": "primary", "email": "primary@example.test", "loginGen": 1},
                "guimondbuchinsky": {"id": "guimondbuchinsky", "email": "backup@example.test", "loginGen": 1}
            }
        }),
    )
    .unwrap();

    // Use a timestamp strictly after the freshly written slot token file's mtime.
    let now_ep = epoch() as i64 + 60;
    // Seed quota cache: primary is fresh (10m ago), backup is stale (>6h ago).
    save_quota_cache_in(
        &state_root,
        &json!({
            "schemaVersion": QUOTA_CACHE_SCHEMA_VERSION,
            "updatedEpoch": now_ep - 600,
            "accounts": {
                "primary": {
                    "fetchedAt": format_epoch(now_ep - 600, false, "%Y-%m-%dT%H:%M:%SZ"),
                    "fetchedEpoch": now_ep - 600,
                    "ok": true,
                    "entries": []
                },
                "guimondbuchinsky": {
                    "fetchedAt": format_epoch(now_ep - 7 * 3600, false, "%Y-%m-%dT%H:%M:%SZ"),
                    "fetchedEpoch": now_ep - 7 * 3600,
                    "ok": true,
                    "entries": []
                }
            }
        }),
    )
    .unwrap();

    let cli_cf = CRED_FILES
        .iter()
        .find(|c| c.slot_name == "antigravity-cli-oauth-token")
        .unwrap();

    // 1. Keepalive refreshes ONLY the idle backup slot and writes back refreshed credentials
    //    under the `login_gen` guard (preserving refresh_token).
    let fetched_ids = std::sync::Mutex::new(Vec::<String>::new());
    let cache_after = refresh_backup_slots_keepalive_in(
        &root,
        &state_root,
        Some("primary"),
        BACKUP_KEEPALIVE_INTERVAL_SECS,
        || now_ep,
        |id, email| {
            fetched_ids.lock().unwrap().push(id.to_string());
            // Simulate isolated fetch writing refreshed token back under `login_gen` guard.
            let start_gen = slot_login_gen(&load_state(&root), id);
            let refreshed_bytes = serde_json::to_vec_pretty(&json!({
                "auth_method": "consumer",
                "id_token_email": email,
                "token": {
                    "access_token": "BKP-V2-KEEPALIVE",
                    "refresh_token": "",
                    "expiry": "2026-11-25T16:00:00Z",
                    "token_type": "Bearer"
                }
            }))
            .unwrap();
            let dst = slot_dir(&root, id).join(cli_cf.slot_name);
            let mut refreshed_creds = 0;
            if slot_login_gen(&load_state(&root), id) == start_gen {
                if let Some(merged) =
                    prepare_slot_file_writeback(cli_cf, &dst, &refreshed_bytes, email)
                {
                    write_secret_0600(&dst, &merged, true).unwrap();
                    refreshed_creds = 1;
                }
            }
            SlotQuotaFetch {
                id: id.to_string(),
                ok: true,
                identity_mismatch: false,
                expected_email: email.to_string(),
                observed_email: String::new(),
                error: None,
                parsed: ParsedAgyUsage::default(),
                refreshed_creds,
            }
        },
    )
    .unwrap();
    assert_eq!(*fetched_ids.lock().unwrap(), vec!["guimondbuchinsky".to_string()]);
    assert_eq!(cache_after["accounts"]["guimondbuchinsky"]["refreshedCreds"], 1);
    let bkp_tok: Value = serde_json::from_slice(
        &fs::read(backup_slot.join("antigravity-cli-oauth-token")).unwrap(),
    )
    .unwrap();
    assert_eq!(bkp_tok["token"]["access_token"], "BKP-V2-KEEPALIVE");
    assert_eq!(bkp_tok["token"]["refresh_token"], "REF-BKP-V1");

    // 2. Immediately running keepalive again is a no-op (backup is now fresh within 6h).
    let fetched_again = std::sync::Mutex::new(Vec::<String>::new());
    let _ = refresh_backup_slots_keepalive_in(
        &root,
        &state_root,
        Some("primary"),
        BACKUP_KEEPALIVE_INTERVAL_SECS,
        || now_ep + 3600,
        |id, email| {
            fetched_again.lock().unwrap().push(id.to_string());
            SlotQuotaFetch::error_result(id, email, "should not run".into())
        },
    )
    .unwrap();
    assert!(fetched_again.lock().unwrap().is_empty());

    // 3. When backup hits 401 on a later keepalive, `authFailedEpoch` + sanitized `lastError`
    //    are recorded, `enrich_quota_for_snapshot` exposes them even with `fetchedEpoch == 0`,
    //    and non-force refresh stops hammering the dead slot.
    let later_ep = now_ep + 8 * 3600;
    // Simulate first-time 401 (clear prior fetchedEpoch to verify L945 bug is fixed).
    save_quota_cache_in(&state_root, &json!({"schemaVersion": 1, "accounts": {}})).unwrap();
    let cache_401 = refresh_backup_slots_keepalive_in(
        &root,
        &state_root,
        Some("primary"),
        BACKUP_KEEPALIVE_INTERVAL_SECS,
        || later_ep,
        |id, email| {
            SlotQuotaFetch::error_result(
                id,
                email,
                "HTTP 401 Unauthorized: invalid_grant for backup@example.test Bearer ya29.LEAKED_SECRET".into(),
            )
        },
    )
    .unwrap();
    let acct_401 = &cache_401["accounts"]["guimondbuchinsky"];
    assert_eq!(acct_401["authFailedEpoch"].as_i64(), Some(later_ep));
    let last_err = acct_401["lastError"].as_str().unwrap_or("");
    assert!(!last_err.contains("backup@example.test"), "leaked email: {last_err}");
    assert!(!last_err.contains("ya29.LEAKED_SECRET"), "leaked token: {last_err}");

    let enriched = enrich_quota_for_snapshot(acct_401, later_ep + 60)
        .expect("authFailed slot with fetchedEpoch==0 must still be enriched");
    assert_eq!(enriched["authFailedEpoch"].as_i64(), Some(later_ep));
    assert!(enriched["lastError"].as_str().is_some());

    let failures = detect_auth_failures_in(&state_root);
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].id, "guimondbuchinsky");

    // Non-force refresh skips already-authFailed slot (no repeated 401 spam).
    let opts = QuotaRefreshOptions::auto_stale(60, None);
    assert!(
        !slot_needs_refresh(&root, &cache_401, "guimondbuchinsky", later_ep + 3600, &opts),
        "already-authFailed slot must be skipped on non-force refresh"
    );

    // 4a. Clearing after re-login immediately removes auth failure state.
    assert!(clear_slot_auth_failed_in(&state_root, "guimondbuchinsky").unwrap());
    assert!(detect_auth_failures_in(&state_root).is_empty());

    // 4b. Re-marking auth failed, then forced refresh succeeding also self-heals.
    mark_slot_auth_failed_in(&state_root, "guimondbuchinsky", later_ep + 100, "401 invalid_grant")
        .unwrap();
    assert_eq!(detect_auth_failures_in(&state_root).len(), 1);
    let healed = refresh_quotas_singleflight_in(
        &root,
        &state_root,
        &QuotaRefreshOptions::forced(),
        || later_ep + 200,
        |id, email| SlotQuotaFetch {
            id: id.to_string(),
            ok: true,
            identity_mismatch: false,
            expected_email: email.to_string(),
            observed_email: String::new(),
            error: None,
            parsed: ParsedAgyUsage::default(),
            refreshed_creds: 0,
        },
    )
    .unwrap();
    assert!(healed["accounts"]["guimondbuchinsky"].get("authFailedEpoch").is_none());
    assert!(detect_auth_failures_in(&state_root).is_empty());
}

#[test]
fn agy_404_error_detector_matches_strictly_and_excludes_non_404_errors() {
    assert!(is_agy_entity_not_found_404_error(
        r#"AGY_ERROR: {"short_error":"NOT_FOUND (code 404): Requested entity was not found.","status":"NOT_FOUND","error_code":404,"code_kind":"http","retryable":false}"#
    ));
    assert!(is_agy_entity_not_found_404_error(
        r#"AGY_ERROR: {"status": "NOT_FOUND", "error_code": 404, "short_error": "Requested entity was not found."}"#
    ));
    assert!(is_agy_entity_not_found_404_error(
        "NOT_FOUND (code 404): Requested entity was not found."
    ));
    // Clipped JSON without closing brace still matches when both fields are intact.
    assert!(is_agy_entity_not_found_404_error(
        r#"AGY_ERROR: {"status":"NOT_FOUND","error_code":404,"short_error":"Requested entity..."#
    ));

    // Strict fail-closed exclusions:
    assert!(!is_agy_entity_not_found_404_error(""));
    assert!(!is_agy_entity_not_found_404_error("HTTP 404 Not Found"));
    assert!(!is_agy_entity_not_found_404_error("Error 404: file not found"));
    assert!(!is_agy_entity_not_found_404_error(
        r#"AGY_ERROR: {"short_error":"UNAUTHENTICATED (code 401): Expected OAuth 2 access token","status":"UNAUTHENTICATED","error_code":401}"#
    ));
    assert!(!is_agy_entity_not_found_404_error(
        r#"AGY_ERROR: {"short_error":"PERMISSION_DENIED (code 403): Forbidden","status":"PERMISSION_DENIED","error_code":403}"#
    ));
    assert!(!is_agy_entity_not_found_404_error(
        r#"AGY_ERROR: {"short_error":"RESOURCE_EXHAUSTED (code 429): Individual quota reached.","status":"RESOURCE_EXHAUSTED","error_code":429}"#
    ));
    assert!(!is_agy_entity_not_found_404_error(
        r#"AGY_ERROR: {"short_error":"NOT_FOUND (code 404): Model not found","status":"NOT_FOUND","error_code":404}"#
    ));
    assert!(!is_agy_entity_not_found_404_error(
        "Invalid model selection: gemini-foo is not recognized as a known model"
    ));
    assert!(!is_agy_entity_not_found_404_error(
        r#"AGY_ERROR: {"status":"NOT_FOUND","error_code":500}"#
    ));
    assert!(!is_agy_entity_not_found_404_error(
        r#"AGY_ERROR: {"status":"INTERNAL","error_code":404}"#
    ));
    assert!(!is_agy_entity_not_found_404_error(
        r#"AGY_ERROR: {"status":"NOT_FOUND","error_code":4040}"#
    ));
    assert!(!is_agy_entity_not_found_404_error("connection reset by peer"));
}

#[test]
fn attempt_agy_404_error_checks_events_and_stderr_safely() {
    let base = std::env::temp_dir().join(format!(
        "delegate-agy-404-attempt-{}-{}",
        std::process::id(),
        now_ns()
    ));
    fs::create_dir_all(&base).unwrap();

    // 1. Detected via turn_error in events.jsonl for the matching attempt.
    write(
        base.join("events.jsonl"),
        format!(
            "{}\n",
            json!({
                "e": "turn_error",
                "attempt": 1,
                "detail": r#"AGY_ERROR: {"short_error":"NOT_FOUND (code 404): Requested entity was not found.","status":"NOT_FOUND","error_code":404}"#
            })
        ),
    )
    .unwrap();
    let hit = attempt_agy_404_error(&base, 1).expect("attempt 1 404 hit");
    assert!(hit.contains("NOT_FOUND"), "{hit}");

    // 2. Any explicit non-404 turn_error (401, 403, transient 429, 500, network) must
    // fail-closed and NEVER fall through to a stale 404 in stderr.log.
    write(
        base.join("stderr.log"),
        "NOT_FOUND (code 404): Requested entity was not found.\n",
    )
    .unwrap();
    for (att, detail) in [
        (
            2i64,
            r#"AGY_ERROR: {"short_error":"UNAUTHENTICATED (code 401)","status":"UNAUTHENTICATED","error_code":401}"#,
        ),
        (
            3i64,
            r#"AGY_ERROR: {"short_error":"PERMISSION_DENIED (code 403): Forbidden","status":"PERMISSION_DENIED","error_code":403}"#,
        ),
        (
            4i64,
            r#"AGY_ERROR: {"short_error":"Too Many Requests (code 429): rate limit exceeded","status":"TOO_MANY_REQUESTS","error_code":429}"#,
        ),
        (5i64, "INTERNAL (code 500): upstream service error"),
        (6i64, "connection reset by peer"),
    ] {
        append(
            base.join("events.jsonl"),
            &format!(
                "{}\n",
                json!({
                    "e": "turn_error",
                    "attempt": att,
                    "detail": detail,
                })
            ),
        )
        .unwrap();
        assert!(
            attempt_agy_404_error(&base, att).is_none(),
            "attempt {att} ({detail}) must fail-closed despite stale 404 in stderr.log"
        );
    }

    // 3. Generic placeholder turn_error ("ERROR") may still fall back to clean stderr.log 404.
    append(
        base.join("events.jsonl"),
        &format!(
            "{}\n",
            json!({
                "e": "turn_error",
                "attempt": 7,
                "detail": "ERROR",
            })
        ),
    )
    .unwrap();
    let hit_placeholder =
        attempt_agy_404_error(&base, 7).expect("placeholder ERROR falls back to clean stderr 404");
    assert!(hit_placeholder.contains("NOT_FOUND (code 404)"), "{hit_placeholder}");

    // 4. Stderr-only 404 (no turn_error for attempt) is detected.
    let base2 = base.join("stderr-only");
    fs::create_dir_all(&base2).unwrap();
    write(
        base2.join("stderr.log"),
        "some preamble\nAGY_ERROR: {\"short_error\":\"NOT_FOUND (code 404): Requested entity was not found.\",\"status\":\"NOT_FOUND\",\"error_code\":404}\n",
    )
    .unwrap();
    let hit2 = attempt_agy_404_error(&base2, 1).expect("stderr 404 hit");
    assert!(hit2.contains("NOT_FOUND (code 404)"), "{hit2}");

    // 5. Stderr tail with an older 404 followed by 401 / 403 / 429 / model-missing must
    // fail-closed (never skip past the excluded error to match the earlier 404 line).
    for (tag, trailing_err) in [
        ("401", r#"AGY_ERROR: {"short_error":"UNAUTHENTICATED (code 401)","status":"UNAUTHENTICATED","error_code":401}"#),
        ("403", r#"AGY_ERROR: {"short_error":"PERMISSION_DENIED (code 403): Forbidden","status":"PERMISSION_DENIED","error_code":403}"#),
        ("429", "HTTP 429 Too Many Requests: rate limit exceeded"),
        ("model-missing", "Model not found: gemini-unknown"),
    ] {
        let mixed = base.join(format!("stderr-mixed-{tag}"));
        fs::create_dir_all(&mixed).unwrap();
        write(
            mixed.join("stderr.log"),
            format!(
                "NOT_FOUND (code 404): Requested entity was not found.\n{trailing_err}\n"
            ),
        )
        .unwrap();
        assert!(
            attempt_agy_404_error(&mixed, 1).is_none(),
            "stderr tail with earlier 404 + trailing {tag} must fail-closed"
        );
    }

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn pending_host_login_defer_apply_cancel_force_and_wrapper_guard() {
    let base = std::env::temp_dir().join(format!(
        "delegate-agy-pending-host-{}-{}",
        std::process::id(),
        now_ns()
    ));
    let root = base.join("agy-accounts");
    let home_dir = base.join("home");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(home_dir.join(".gemini")).unwrap();

    // Seed two valid slots: alpha and beta, with beta currently live in ~/.gemini.
    let seed_slot = |id: &str, email: &str, token: &str| {
        let sdir = slot_dir(&root, id);
        ensure_dir_mode(&sdir, 0o700).unwrap();
        let oauth = json!({
            "access_token": format!("acc-{token}"),
            "refresh_token": format!("ref-{token}"),
            "expiry_date": 1_800_000_000_000i64,
        });
        write_secret_0600(
            &sdir.join("oauth_creds.json"),
            oauth.to_string().as_bytes(),
            true,
        )
        .unwrap();
        let ga = json!({ "active": email, "old": [] });
        write_secret_0600(
            &sdir.join("google_accounts.json"),
            ga.to_string().as_bytes(),
            true,
        )
        .unwrap();
    };
    seed_slot("alpha", "alpha@example.test", "alpha-1");
    seed_slot("beta", "beta@example.test", "beta-1");
    let state = json!({
        "schemaVersion": SCHEMA_VERSION,
        "active": "alpha",
        "accounts": {
            "alpha": { "email": "alpha@example.test", "loginGen": 1 },
            "beta": { "email": "beta@example.test", "loginGen": 1 },
        }
    });
    save_state(&root, &state).unwrap();
    install_slot_to_home(&slot_dir(&root, "beta"), &home_dir).unwrap();

    // Update live beta token expiry to verify save-back during --apply-pending.
    let newer_beta = json!({
        "access_token": "acc-beta-refreshed",
        "refresh_token": "ref-beta-1",
        "expiry_date": 1_900_000_000_000i64,
    });
    write_secret_0600(
        &home_dir.join(".gemini/oauth_creds.json"),
        newer_beta.to_string().as_bytes(),
        false,
    )
    .unwrap();

    // 1. Defer switch to alpha when bare agy is running.
    match defer_host_login_in(&root, &home_dir, "alpha").unwrap() {
        DeferHostLoginOutcome::Deferred {
            previous_host,
            current_host_display,
        } => {
            assert_eq!(previous_host, "beta");
            assert_eq!(current_host_display, "beta");
        }
        _ => panic!("expected Deferred outcome"),
    }
    let pending_path = pending_host_login_path(&root);
    assert!(pending_path.is_file());
    let mode = fs::metadata(&pending_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let pending = load_pending_host_login(&root).unwrap();
    assert_eq!(pending.target, "alpha");
    assert_eq!(pending.previous_host, "beta");
    assert!(!pending.requested_at.is_empty());
    assert_eq!(
        effective_pending_host_login(&root, Some("beta")).as_deref(),
        Some("alpha")
    );
    assert_eq!(effective_pending_host_login(&root, Some("alpha")), None);
    assert_eq!(
        format_live_login_line(&json!({
            "liveSlot": "beta",
            "pendingHostLogin": "alpha"
        })),
        "主控登录（~/.gemini）：beta（已预约下次启动切换至 alpha）"
    );
    // Live ~/.gemini remains on beta.
    assert_eq!(
        live_email(&home_dir).as_deref(),
        Some("beta@example.test")
    );

    // 2. --apply-pending keeps pending untouched while a bare agy is still running.
    let bare = vec![RunningAgy {
        pid: 4242,
        delegate_run: None,
        run_name: None,
        repo: None,
        tier: None,
        mode: None,
        role: None,
        round: None,
        account: Some("beta".to_string()),
        cmdline: "agy".to_string(),
        started_epoch: Some(1_700_000_000),
        is_overlay: false,
    }];
    match apply_pending_host_login_in_with(&root, &home_dir, &json!({}), || bare.clone())
        .unwrap()
    {
        ApplyPendingOutcome::KeptDueToBareAgy { target, bare: b } => {
            assert_eq!(target, "alpha");
            assert_eq!(b.len(), 1);
        }
        _ => panic!("expected KeptDueToBareAgy"),
    }
    assert!(pending_path.is_file());
    assert_eq!(
        live_email(&home_dir).as_deref(),
        Some("beta@example.test")
    );

    // 3. --apply-pending when no bare agy runs: saves back beta, installs alpha, clears pending.
    match apply_pending_host_login_in_with(&root, &home_dir, &json!({}), Vec::new).unwrap() {
        ApplyPendingOutcome::Applied { target, install } => {
            assert_eq!(target, "alpha");
            assert_eq!(install.saved_back_id.as_deref(), Some("beta"));
            assert!(install.saved_back_files > 0);
            assert!(install.installed > 0);
        }
        _ => panic!("expected Applied"),
    }
    assert!(!pending_path.exists());
    assert_eq!(
        live_email(&home_dir).as_deref(),
        Some("alpha@example.test")
    );
    let saved_beta: Value =
        serde_json::from_str(&read(slot_dir(&root, "beta").join("oauth_creds.json"))).unwrap();
    assert_eq!(saved_beta["access_token"], "acc-beta-refreshed");

    // 4. Defer beta, then calling defer on current live slot (alpha) clears pending.
    assert!(matches!(
        defer_host_login_in(&root, &home_dir, "beta").unwrap(),
        DeferHostLoginOutcome::Deferred { .. }
    ));
    assert!(pending_path.is_file());
    match defer_host_login_in(&root, &home_dir, "alpha").unwrap() {
        DeferHostLoginOutcome::AlreadyCurrentHost { cleared_pending } => {
            assert!(cleared_pending);
        }
        _ => panic!("expected AlreadyCurrentHost clearing pending"),
    }
    assert!(!pending_path.exists());

    // 5. Immediate / --force install clears any existing pending file.
    save_pending_host_login(&root, "beta", "alpha").unwrap();
    assert!(pending_path.is_file());
    let mut cur_state = load_state(&root);
    save_back_and_install_host_login(&root, &home_dir, &mut cur_state, "beta", false).unwrap();
    assert!(!pending_path.exists());
    assert_eq!(live_email(&home_dir).as_deref(), Some("beta@example.test"));

    // 6. --apply-pending cleans up if target slot was removed, without erroring.
    save_pending_host_login(&root, "ghost", "beta").unwrap();
    match apply_pending_host_login_in_with(&root, &home_dir, &json!({}), Vec::new).unwrap() {
        ApplyPendingOutcome::ClearedWarning { reason, .. } => {
            assert_eq!(reason, "target_unavailable");
        }
        _ => panic!("expected ClearedWarning for missing target slot"),
    }
    assert!(!pending_path.exists());

    // 7. restore-entry wrapper contains zero-overhead stat guard and Managed-by comment.
    let wrapper = build_agy_entry_wrapper("\"$HOME/.local/libexec/agy\"");
    assert!(wrapper.contains("# Managed by delegate"), "{wrapper}");
    assert!(
        wrapper.contains(
            "[ -f \"${XDG_CONFIG_HOME:-$HOME/.config}/delegate/agy-accounts/pending-host-login.json\" ]"
        ),
        "{wrapper}"
    );
    assert!(wrapper.contains("DELEGATE_AGY_HOME_OVERLAY"), "{wrapper}");
    assert!(wrapper.contains("DELEGATE_AGENT"), "{wrapper}");
    assert!(wrapper.contains("agy login --apply-pending || true"), "{wrapper}");
    assert!(
        wrapper.contains("exec \"$HOME/.local/libexec/agy\" \"$@\""),
        "{wrapper}"
    );

    let _ = fs::remove_dir_all(&base);
}
