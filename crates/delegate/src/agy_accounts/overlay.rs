use super::*;

/// Private credential overlay HOME for a single delegate-launched `agy` process.
///
/// Copies `CRED_FILES` from the selected account slot (resolved under `.lock` before spawn)
/// into a `0700` temporary HOME while symlinking all non-credential entries of `$HOME`,
/// `$HOME/.gemini`, `$HOME/.gemini/antigravity-cli`, `$HOME/.gemini/antigravity`, and
/// `$XDG_CONFIG_HOME` back to the real directories so sessions, settings, skills, caches,
/// and child toolchains (`.cargo`, `.gitconfig`, `.local`, etc.) work transparently.
///
/// On exit (`finish()`), any refreshed `CRED_FILES` are validated, merged (preserving existing
/// `refresh_token` if omitted), and atomically saved back (`0600`) under `.lock` to **this
/// process's own account slot** if its `loginGen` has not changed. Real `~/.gemini` is never
/// read from or written to by delegate runs.
pub struct AgyCredOverlay {
    pub(super) temp_home: TempHome,
    pub(super) real_home: PathBuf,
    pub(super) root: PathBuf,
    pub(super) account_id: String,
    pub(super) account_email: String,
    pub(super) login_gen: u64,
    pub(super) before: BTreeMap<&'static str, Option<Vec<u8>>>,
    pub(super) finished: bool,
}

impl AgyCredOverlay {
    /// Prepare a private credential overlay for the currently active `agy` account slot.
    ///
    /// NEVER triggers automatic account selection or quota refresh (used by `probe` and
    /// explicit active-slot tooling).
    pub fn prepare_active() -> Res<(Option<String>, Option<Self>)> {
        let prep = Self::prepare_for_session_with_opts(None, "", "", false, None, None)?;
        Ok((prep.account_id, prep.overlay))
    }

    /// Prepare a private credential overlay for an explicit slot (or active if `None`),
    /// NEVER triggering automatic account selection or quota refresh (used by `AuthRefresh` probe).
    pub fn prepare_for_account(account_id: Option<&str>) -> Res<(Option<String>, Option<Self>)> {
        let pinned = account_id.map(str::trim).filter(|s| !s.is_empty());
        let prep = Self::prepare_for_session_with_opts(pinned, "", "", false, None, None)?;
        Ok((prep.account_id, prep.overlay))
    }

    pub fn prepare_for_session_with_opts(
        pinned_id: Option<&str>,
        model: &str,
        thinking: &str,
        allow_auto_switch: bool,
        preferred_account: Option<&str>,
        current_run_dir: Option<&Path>,
    ) -> Res<PreparedAgyAccount> {
        Self::prepare_for_session_with_pin_target(
            pinned_id,
            model,
            thinking,
            allow_auto_switch,
            preferred_account,
            current_run_dir,
            None,
        )
    }

    pub fn prepare_for_session_with_pin_target(
        pinned_id: Option<&str>,
        model: &str,
        thinking: &str,
        allow_auto_switch: bool,
        preferred_account: Option<&str>,
        current_run_dir: Option<&Path>,
        pin_target: Option<(&Path, &str)>,
    ) -> Res<PreparedAgyAccount> {
        let root = accounts_root();
        if !accounts_meta_path(&root).is_file() {
            return Err(format!(
                "未配置 agy 账号槽位（{} 不存在）；委派不再使用本机 ~/.gemini 凭据。请先运行 `delegate agy account add <id>` 添加账号，再运行 `delegate agy account use <id|auto>`。",
                accounts_meta_path(&root).display()
            ));
        }
        let real_home = home();
        let real_xdg_config = config_dir()
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| real_home.join(".config"));
        let state_root = state_dir();
        let cfg = load_agy_auto_switch_config();
        let pinned = pinned_id.map(str::trim).filter(|s| !s.is_empty());
        let preferred = preferred_account.map(str::trim).filter(|s| !s.is_empty());

        // Ensure model catalogs are ready BEFORE taking `accounts/.lock` (fast no-op when
        // already populated; sync on missing/version-changed, background on stale).
        if allow_auto_switch && crate::agy::is_agy(model) {
            let _ = ensure_model_catalogs_ready();
        }

        // Lazy singleflight quota refresh BEFORE taking `accounts/.lock` (only for new sessions
        // in `auto` mode with >= 2 configured slots).
        if pinned.is_none() && preferred.is_none() && allow_auto_switch {
            let pre_state = load_state(&root);
            let slot_count = pre_state["accounts"].as_object().map_or(0, Map::len);
            if is_auto_mode_state(&pre_state) && slot_count >= 2 {
                let pool_cur = load_pool_current_in(&state_root);
                let running = count_running_writers(&state_root, current_run_dir);
                let now_ep = epoch() as i64;
                let min_secs = (cfg.refresh_minutes as i64 * 60).max(60);
                let pool = classify_model_pool(model);
                let active_id = pre_state["active"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let current_id = pool
                    .and_then(|p| pool_cur.get(&p).cloned())
                    .filter(|id| pre_state["accounts"].get(id.as_str()).is_some())
                    .or(active_id);

                let pre_cache = load_quota_cache_in(&state_root);
                let current_is_fresh_green = if let (Some(ref cid), Some(p)) = (&current_id, pool) {
                    let cur_opts = QuotaRefreshOptions::auto_stale(min_secs, Some(vec![cid.clone()]));
                    let fresh = !slot_needs_refresh(&root, &pre_cache, cid, now_ep, &cur_opts);
                    let healthy = check_slot_health(&root, &pre_state, &pre_cache, cid).is_ok();
                    let has_model =
                        !acct_known_missing_model(&pre_cache["accounts"][cid], model, thinking, now_ep);
                    let k = running.get(&(cid.clone(), p)).copied().unwrap_or(0);
                    let eval = evaluate_slot_pool(&pre_cache["accounts"][cid], p, &cfg, k, now_ep);
                    fresh && healthy && has_model && eval.tier == QuotaTier::Green
                } else {
                    false
                };

                if !current_is_fresh_green {
                    // Step 1: refresh current slot first if stale.
                    if let Some(ref cid) = current_id {
                        let cur_opts = QuotaRefreshOptions::auto_stale(min_secs, Some(vec![cid.clone()]));
                        let _ = refresh_quotas_singleflight(None, &cur_opts);
                    }
                    // Step 2: check if current slot is now Green; if not, refresh remaining slots.
                    let after_cur_cache = load_quota_cache_in(&state_root);
                    let after_now = epoch() as i64;
                    let now_green = if let (Some(ref cid), Some(p)) = (&current_id, pool) {
                        let healthy =
                            check_slot_health(&root, &pre_state, &after_cur_cache, cid).is_ok();
                        let has_model = !acct_known_missing_model(
                            &after_cur_cache["accounts"][cid],
                            model,
                            thinking,
                            after_now,
                        );
                        let k = running.get(&(cid.clone(), p)).copied().unwrap_or(0);
                        let eval = evaluate_slot_pool(
                            &after_cur_cache["accounts"][cid],
                            p,
                            &cfg,
                            k,
                            after_now,
                        );
                        healthy && has_model && eval.tier == QuotaTier::Green
                    } else {
                        false
                    };
                    if !now_green {
                        let all_opts = QuotaRefreshOptions::auto_stale(min_secs, None);
                        let _ = refresh_quotas_singleflight(None, &all_opts);
                    }
                }
                // Conservative background keepalive for long-idle healthy backup slots in `auto`
                // mode when sticky green-tier selection skips refreshing them.
                let keepalive_cache = load_quota_cache_in(&state_root);
                let due_backups = find_due_keepalive_slots(
                    &root,
                    &pre_state,
                    &keepalive_cache,
                    current_id.as_deref(),
                    epoch() as i64,
                    BACKUP_KEEPALIVE_INTERVAL_SECS,
                );
                if !due_backups.is_empty() {
                    spawn_background_keepalive_refresh();
                }
            }
        }

        // Hold `accounts/.lock` across reading active runs + pool pointers, selecting the slot,
        // updating `poolCurrent`, and pre-writing `meta.json[pin_key]` so simultaneous dispatches
        // serialize cleanly and immediately observe each other's assigned `agyAccount`.
        let _lock = acquire_accounts_lock(&root)?;
        let quota_cache = load_quota_cache_in(&state_root);
        let pool_cur = load_pool_current_in(&state_root);
        let active_runs = crate::launch::machine_runs(&state_root);
        let running_writers = count_running_writers_in(&active_runs, current_run_dir);
        let running_totals = count_running_totals_in(&active_runs, current_run_dir);
        let (prep, pointer_update) = Self::prepare_for_session_locked(
            &root,
            &real_home,
            &real_xdg_config,
            pinned,
            preferred,
            model,
            thinking,
            allow_auto_switch,
            &cfg,
            &quota_cache,
            &pool_cur,
            &running_writers,
            &running_totals,
            epoch() as i64,
        )?;
        if let Some((pool, new_id)) = pointer_update {
            let _ = set_pool_current_in(&state_root, pool, &new_id);
        }
        if let (Some((meta_path, pin_key)), Some(ref acct)) = (pin_target, &prep.account_id) {
            if meta_path.is_file() {
                let mut disk = json(meta_path);
                if disk.is_object() && s(&disk, pin_key) != acct.as_str() {
                    disk[pin_key] = json!(acct);
                    let _ = write_json(meta_path, &disk);
                }
            }
        }
        Ok(prep)
    }

    #[cfg(test)]
    pub(super) fn prepare_active_for(
        root: &Path,
        real_home: &Path,
        real_xdg_config: &Path,
    ) -> Res<(Option<String>, Option<Self>)> {
        let empty_quota = json!({"accounts": {}});
        let (prep, _) = Self::prepare_for_session_full(
            root,
            real_home,
            real_xdg_config,
            None,
            None,
            "",
            "",
            false,
            &AgyAutoSwitchConfig::default(),
            &empty_quota,
            &BTreeMap::new(),
            &BTreeMap::new(),
            epoch() as i64,
        )?;
        Ok((prep.account_id, prep.overlay))
    }

    #[cfg(test)]
    pub(super) fn prepare_for_session_in(
        root: &Path,
        real_home: &Path,
        real_xdg_config: &Path,
        pinned_id: Option<&str>,
        model: &str,
        quota_cache: &Value,
        now_ep: i64,
    ) -> Res<PreparedAgyAccount> {
        let (prep, _) = Self::prepare_for_session_full(
            root,
            real_home,
            real_xdg_config,
            pinned_id,
            None,
            model,
            "",
            false,
            &AgyAutoSwitchConfig::default(),
            quota_cache,
            &BTreeMap::new(),
            &BTreeMap::new(),
            now_ep,
        )?;
        Ok(prep)
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn prepare_for_session_full(
        root: &Path,
        real_home: &Path,
        real_xdg_config: &Path,
        pinned_id: Option<&str>,
        preferred_account: Option<&str>,
        model: &str,
        thinking: &str,
        allow_auto_switch: bool,
        auto_cfg: &AgyAutoSwitchConfig,
        quota_cache: &Value,
        pool_current: &BTreeMap<QuotaPool, String>,
        running_writers: &BTreeMap<(String, QuotaPool), usize>,
        now_ep: i64,
    ) -> Res<(PreparedAgyAccount, Option<(QuotaPool, String)>)> {
        let _lock = acquire_accounts_lock(root)?;
        let running_totals = aggregate_running_totals(running_writers);
        Self::prepare_for_session_locked(
            root,
            real_home,
            real_xdg_config,
            pinned_id,
            preferred_account,
            model,
            thinking,
            allow_auto_switch,
            auto_cfg,
            quota_cache,
            pool_current,
            running_writers,
            &running_totals,
            now_ep,
        )
    }

    /// Caller MUST hold `accounts/.lock`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn prepare_for_session_locked(
        root: &Path,
        real_home: &Path,
        real_xdg_config: &Path,
        pinned_id: Option<&str>,
        preferred_account: Option<&str>,
        model: &str,
        thinking: &str,
        allow_auto_switch: bool,
        auto_cfg: &AgyAutoSwitchConfig,
        quota_cache: &Value,
        pool_current: &BTreeMap<QuotaPool, String>,
        running_writers: &BTreeMap<(String, QuotaPool), usize>,
        running_totals: &BTreeMap<String, usize>,
        now_ep: i64,
    ) -> Res<(PreparedAgyAccount, Option<(QuotaPool, String)>)> {
        let state = load_state(root);
        let active_id = state["active"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let pinned = pinned_id.map(str::trim).filter(|s| !s.is_empty());
        let preferred = preferred_account.map(str::trim).filter(|s| !s.is_empty());
        let mut pointer_update: Option<(QuotaPool, String)> = None;

        let (selected_id, switched) = if let Some(pin) = pinned {
            if let Some(reason) =
                check_pinned_slot_unavailability(root, &state, quota_cache, pin, model, now_ep)
            {
                let can_fallback_to_active = active_id.as_deref().is_some_and(|act| {
                    act != pin
                        && state["accounts"].get(act).is_some()
                        && slot_has_core_token(&slot_dir(root, act))
                });
                if can_fallback_to_active {
                    let act = active_id.clone().unwrap();
                    (
                        Some(act.clone()),
                        Some(AgyAccountSwitch {
                            kind: "fallback".to_string(),
                            from: pin.to_string(),
                            to: act,
                            model: None,
                            reason,
                            pool: classify_model_pool(model).map(|p| p.key().to_string()),
                            from_quota: None,
                            to_quota: None,
                            cache_age_secs: None,
                        }),
                    )
                } else if state["accounts"].get(pin).is_some()
                    && slot_has_core_token(&slot_dir(root, pin))
                {
                    // No distinct active account to fall back to; stay on pinned slot.
                    (Some(pin.to_string()), None)
                } else {
                    (None, None)
                }
            } else {
                (Some(pin.to_string()), None)
            }
        } else if let Some(pref) = preferred {
            if state["accounts"].get(pref).is_some() && slot_has_core_token(&slot_dir(root, pref)) {
                (Some(pref.to_string()), None)
            } else {
                (active_id.clone(), None)
            }
        } else if allow_auto_switch && is_auto_mode_state(&state) {
            let decision = select_account_for_new_session_with_totals_in(
                root,
                &state,
                quota_cache,
                pool_current,
                running_writers,
                running_totals,
                model,
                thinking,
                true,
                auto_cfg,
                now_ep,
            );
            if decision.selected_id.is_none() {
                preflight_agy_model_catalog_check_in(
                    root,
                    &state,
                    quota_cache,
                    model,
                    thinking,
                    None,
                    now_ep,
                )?;
            }
            if decision.pointer_changed {
                if let (Some(p), Some(ref sel)) = (decision.pool, &decision.selected_id) {
                    pointer_update = Some((p, sel.clone()));
                }
            }
            (decision.selected_id, decision.switched)
        } else {
            (active_id.clone(), None)
        };

        let Some(selected_id) = selected_id else {
            return Err(
                "未选中可用的 agy 账号槽位；委派不再回退到本机 ~/.gemini 凭据。请先运行 `delegate agy account add <id>` 添加账号，再运行 `delegate agy account use <id|auto>`。"
                    .to_string(),
            );
        };
        let sdir = slot_dir(root, &selected_id);
        if !slot_has_core_token(&sdir) {
            return Err(format!(
                "agy 账号槽位 {selected_id:?} 缺少核心 OAuth 令牌（{}）；委派不再回退到本机 ~/.gemini 凭据。请运行 `delegate agy account add {selected_id} --overwrite` 或 `delegate agy login {selected_id} --reauth` 重新登录。",
                sdir.display()
            ));
        }
        let account_email = {
            let stored = s(&state["accounts"][&selected_id], "email");
            if !stored.is_empty() {
                stored.to_string()
            } else {
                slot_email(&sdir).unwrap_or_default()
            }
        };
        let login_gen = slot_login_gen(&state, &selected_id);

        let temp_home = TempHome::create()?;
        let ov = &temp_home.path;

        // 1. Top-level HOME entries (everything except .gemini and .config).
        symlink_dir_entries_except(real_home, ov, &[".gemini", ".config"])?;

        // 2. .config overlay (isolate only .config/antigravity/credential-user-scope).
        let ov_cfg = ov.join(".config");
        let ov_cfg_ag = ov_cfg.join("antigravity");
        fs::create_dir_all(&ov_cfg_ag)
            .map_err(|e| format!("create {}: {e}", ov_cfg_ag.display()))?;
        let _ = fs::set_permissions(&ov_cfg_ag, fs::Permissions::from_mode(0o700));
        symlink_dir_entries_except(real_xdg_config, &ov_cfg, &["antigravity"])?;
        symlink_dir_entries_except(
            &real_xdg_config.join("antigravity"),
            &ov_cfg_ag,
            &["credential-user-scope"],
        )?;

        // 3. .gemini overlay (isolate only the 5 credential files; share sessions/settings/logs).
        let real_gem = real_home.join(".gemini");
        let real_cli = real_gem.join("antigravity-cli");
        let real_ag = real_gem.join("antigravity");
        // Ensure persistent conversation/brain directories exist in real HOME so newly created
        // conversations survive overlay cleanup and can be resumed by later `reply` runs.
        for sub in ["conversations", "brain"] {
            let _ = fs::create_dir_all(real_cli.join(sub));
        }
        let ov_gem = ov.join(".gemini");
        let ov_cli = ov_gem.join("antigravity-cli");
        let ov_ag = ov_gem.join("antigravity");
        fs::create_dir_all(&ov_cli).map_err(|e| format!("create {}: {e}", ov_cli.display()))?;
        fs::create_dir_all(&ov_ag).map_err(|e| format!("create {}: {e}", ov_ag.display()))?;

        symlink_dir_entries_except(
            &real_gem,
            &ov_gem,
            &[
                "oauth_creds.json",
                "google_accounts.json",
                "jetski-standalone-oauth-token",
                "antigravity-cli",
                "antigravity",
            ],
        )?;
        symlink_dir_entries_except(&real_cli, &ov_cli, &["antigravity-oauth-token"])?;
        symlink_dir_entries_except(&real_ag, &ov_ag, &["antigravity-oauth-token"])?;

        // 4. Copy private 0600 credentials from the selected slot into the overlay.
        install_slot_to_home(&sdir, ov)?;

        // 5. Snapshot pre-run credential bytes to detect refreshes on exit.
        let mut before = BTreeMap::new();
        for cf in CRED_FILES {
            let bytes = fs::read(ov.join(cf.home_rel)).ok();
            before.insert(cf.slot_name, bytes);
        }

        let id_copy = selected_id.clone();
        Ok((
            PreparedAgyAccount {
                account_id: Some(id_copy),
                overlay: Some(Self {
                    temp_home,
                    real_home: real_home.to_path_buf(),
                    root: root.to_path_buf(),
                    account_id: selected_id,
                    account_email,
                    login_gen,
                    before,
                    finished: false,
                }),
                switched,
            },
            pointer_update,
        ))
    }

    pub fn overlay_home(&self) -> &Path {
        &self.temp_home.path
    }

    pub fn apply_env(&self, cmd: &mut Command) {
        self.apply_env_with(cmd, |k| env::var_os(k));
    }

    pub(super) fn apply_env_with<F>(&self, cmd: &mut Command, get_env: F)
    where
        F: Fn(&str) -> Option<std::ffi::OsString>,
    {
        cmd.env("HOME", &self.temp_home.path)
            .env("XDG_CONFIG_HOME", self.temp_home.path.join(".config"))
            .env("DELEGATE_AGY_REAL_HOME", &self.real_home)
            .env("DELEGATE_AGY_ACCOUNT", &self.account_id);
        // Keep non-credential XDG paths and Rust toolchain homes anchored to real_home
        // so long-lived daemons (e.g. sccache) spawned by child runs never cache paths
        // under the ephemeral overlay HOME that TempHome::drop removes on exit.
        for (key, rel) in [
            ("XDG_STATE_HOME", ".local/state"),
            ("XDG_CACHE_HOME", ".cache"),
            ("XDG_DATA_HOME", ".local/share"),
            ("RUSTUP_HOME", ".rustup"),
            ("CARGO_HOME", ".cargo"),
        ] {
            if get_env(key).is_none_or(|v| v.is_empty()) {
                cmd.env(key, self.real_home.join(rel));
            }
        }
    }

    /// Save back any credential files refreshed during the child's lifetime into its own
    /// account slot under `.lock`. Never touches real `~/.gemini`. Safe to call multiple times (idempotent).
    pub fn finish(&mut self) -> usize {
        if self.finished {
            return 0;
        }
        self.finished = true;

        let ov_emails = collect_home_cred_emails(&self.temp_home.path);
        let ov_consistent = self.account_email.is_empty()
            || ov_emails
                .iter()
                .all(|(_, e)| e.eq_ignore_ascii_case(&self.account_email));

        let mut refreshed: Vec<(&CredFile, Vec<u8>)> = Vec::new();
        for cf in CRED_FILES {
            if !cred_file_carries_email(cf) && !ov_consistent {
                continue;
            }
            let p = self.temp_home.path.join(cf.home_rel);
            let Ok(after_bytes) = fs::read(&p) else {
                continue;
            };
            if after_bytes.is_empty() {
                continue;
            }
            if self.before.get(cf.slot_name).and_then(Option::as_ref) == Some(&after_bytes) {
                continue;
            }
            if !cred_file_valid_for_email(cf, &after_bytes, &self.account_email) {
                continue;
            }
            refreshed.push((cf, after_bytes));
        }
        if refreshed.is_empty() {
            return 0;
        }

        let Ok(_lock) = acquire_accounts_lock(&self.root) else {
            return 0;
        };
        let mut state = load_state(&self.root);
        if state["accounts"].get(&self.account_id).is_none() {
            return 0;
        }
        // Abort writeback if this slot was re-authenticated or updated by a new login generation
        // since this overlay started.
        if slot_login_gen(&state, &self.account_id) != self.login_gen {
            return 0;
        }
        let sdir = slot_dir(&self.root, &self.account_id);
        let _ = ensure_dir_mode(&sdir, 0o700);
        let mut saved = 0usize;
        for (cf, bytes) in &refreshed {
            let dst = sdir.join(cf.slot_name);
            let Some(merged) =
                prepare_slot_file_writeback(cf, &dst, bytes, &self.account_email)
            else {
                continue;
            };
            if write_secret_0600(&dst, &merged, true).is_ok() {
                saved += 1;
            }
        }
        if saved > 0 {
            if let Some(obj) = state["accounts"][&self.account_id].as_object_mut() {
                obj.insert("lastSyncedAt".into(), json!(iso()));
            }
            let _ = save_state(&self.root, &state);
        }
        saved
    }
}

